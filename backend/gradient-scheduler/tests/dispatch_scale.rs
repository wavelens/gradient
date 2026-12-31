/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use gradient_pool::estimate::{CoreEffect, LogCurve};
use gradient_pool::score::{
    BuildEstimate, ChainRank, InstanceContext, ScoringPolicy, WorkerMetricsView, policy_for,
};
use gradient_pool::{ExpectedJobRelease, ProjectAccess, WorkerCaps};
use gradient_scheduler::jobs::{
    Assignment, HigherScoringWorker, JobTracker, MAX_SCORED_JOBS_PER_REQUEST, PendingComputeJob,
    PendingJob, SCORED_JOBS_PER_FREE_SLOT, build_job_key,
};
use gradient_scheduler::missing_download_paths::StorePathNode;
use gradient_types::ids::{DerivationBuildId, DerivationId, EvaluationId, ProjectId};
use gradient_wire::types::{
    BuildJob, BuildRequirement, BuildSpec, BuildSpecKind, GradientCapabilities, JobKind,
};
use gradient_wire::worker_store_path_bloom_filter::{
    FILTER_BITS_PER_STORE_PATH, WorkerStorePathBloomFilter,
};

const STORE_PATH_PROBE_WORD_COUNT_IN_INPUT_POOL: usize = 200_000;
const PENDING_BUILD_COUNT: usize = 50_000;
const DIRECT_INPUTS_PER_PENDING_BUILD: usize = 20;
const STORE_PATHS_PER_SET: usize = 400;
const REFERENCES_PER_STORE_PATH: usize = 3;
const NUMBER_OF_PROJECTS: usize = 20;
const SUPPORTED_BUILD_ARCHITECTURES: [&str; 2] = ["x86_64-linux", "aarch64-linux"];
const WORKER_COUNT: usize = 200;
const STORE_PATHS_PER_WORKER_BLOOM_FILTER: usize = 100_000;
const WORKER_ONE_JOB_REQUEST_ROUND_COUNT: usize = 5;
const WORKER_DISTINCT_BLOOM_FILTER_CLONE_COUNT: usize = 4;
#[expect(
    clippy::cast_possible_truncation,
    reason = "A filter of 100,000 paths is 250,000 bytes."
)]
const WORKER_BLOOM_FILTER_BYTE_SIZE_FOR_100_000_PATHS: usize =
    (STORE_PATHS_PER_WORKER_BLOOM_FILTER as u64 * FILTER_BITS_PER_STORE_PATH).div_ceil(8) as usize;

struct AllocatedByteCountingAllocator {
    currently_allocated_bytes: AtomicUsize,
    peak_allocated_bytes: AtomicUsize,
    allocation_count: AtomicUsize,
}

impl AllocatedByteCountingAllocator {
    fn add_allocated_bytes_and_raise_peak(&self, bytes: usize) {
        self.allocation_count.fetch_add(1, Ordering::Relaxed);
        let now = self
            .currently_allocated_bytes
            .fetch_add(bytes, Ordering::Relaxed)
            + bytes;
        self.peak_allocated_bytes.fetch_max(now, Ordering::Relaxed);
    }

    fn reset_peak_to_current_allocated_byte_count_and_return_baseline(&self) -> usize {
        let baseline = self.currently_allocated_bytes.load(Ordering::Relaxed);
        self.peak_allocated_bytes.store(baseline, Ordering::Relaxed);
        baseline
    }
}

unsafe impl GlobalAlloc for AllocatedByteCountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            self.add_allocated_bytes_and_raise_peak(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            self.add_allocated_bytes_and_raise_peak(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        self.currently_allocated_bytes
            .fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let moved = unsafe { System.realloc(ptr, layout, new_size) };
        if !moved.is_null() {
            self.currently_allocated_bytes
                .fetch_sub(layout.size(), Ordering::Relaxed);
            self.add_allocated_bytes_and_raise_peak(new_size);
        }
        moved
    }
}

static TEST_ALLOCATION_LOCK: Mutex<()> = Mutex::new(());

#[global_allocator]
static ALLOCATED_BYTE_COUNTING_ALLOCATOR: AllocatedByteCountingAllocator =
    AllocatedByteCountingAllocator {
        currently_allocated_bytes: AtomicUsize::new(0),
        peak_allocated_bytes: AtomicUsize::new(0),
        allocation_count: AtomicUsize::new(0),
    };

fn next_splitmix64_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn build_deterministic_store_path_probe_word_pair_pool() -> Vec<[u64; 2]> {
    let mut state = 1;
    (0..STORE_PATH_PROBE_WORD_COUNT_IN_INPUT_POOL)
        .map(|_| {
            [
                next_splitmix64_u64(&mut state),
                next_splitmix64_u64(&mut state),
            ]
        })
        .collect()
}

fn create_job_tracker_with_50000_pending_builds(pool: &[[u64; 2]]) -> JobTracker {
    create_job_tracker_with_pending_builds(
        &make_unreferenced_inputs(pool),
        PENDING_BUILD_COUNT,
        &SUPPORTED_BUILD_ARCHITECTURES,
        |_| BuildEstimate::default(),
    )
}

type DirectInputPathFn<'a> = Box<dyn Fn(&mut dyn FnMut() -> u64) -> Vec<Arc<StorePathNode>> + 'a>;

fn random_index_below_length(random: &mut dyn FnMut() -> u64, len: usize) -> usize {
    usize::try_from(random()).unwrap_or_default() % len
}

fn make_unreferenced_inputs(pool: &[[u64; 2]]) -> DirectInputPathFn<'_> {
    Box::new(|random| {
        (0..DIRECT_INPUTS_PER_PENDING_BUILD)
            .map(|_| {
                let words = pool[random_index_below_length(random, pool.len())];
                StorePathNode::without_references(Some(words), random() % (64 << 20))
            })
            .collect()
    })
}

fn make_referencing_inputs(pool: &[[u64; 2]]) -> DirectInputPathFn<'static> {
    let mut state = 3;
    let mut random = || next_splitmix64_u64(&mut state);
    let sets: Vec<Vec<Arc<StorePathNode>>> = pool
        .chunks(STORE_PATHS_PER_SET)
        .map(|words| {
            let mut set: Vec<Arc<StorePathNode>> = Vec::with_capacity(words.len());
            for words in words {
                let references = (0..REFERENCES_PER_STORE_PATH.min(set.len()))
                    .map(|_| Arc::clone(&set[random_index_below_length(&mut random, set.len())]))
                    .collect();
                let nar_size = random() % (64 << 20);
                set.push(Arc::new(StorePathNode {
                    store_path_bloom_filter_probe_words: Some(*words),
                    nar_size,
                    download_size: nar_size / 3,
                    references,
                }));
            }
            set
        })
        .collect();
    Box::new(move |random| {
        let set = &sets[random_index_below_length(random, sets.len())];
        (0..DIRECT_INPUTS_PER_PENDING_BUILD)
            .map(|_| Arc::clone(&set[random_index_below_length(random, set.len())]))
            .collect()
    })
}

fn create_job_tracker_with_pending_builds(
    direct_inputs: &DirectInputPathFn<'_>,
    pending_build_count: usize,
    architectures: &[&str],
    estimate_for_random_value: impl Fn(u64) -> BuildEstimate,
) -> JobTracker {
    let mut state = 2;
    let projects: Vec<ProjectId> = (0..NUMBER_OF_PROJECTS)
        .map(|_| ProjectId::now_v7())
        .collect();
    let now = gradient_types::now();
    let mut tracker = JobTracker::new();
    for index in 0..pending_build_count {
        let estimate = estimate_for_random_value(next_splitmix64_u64(&mut state));
        let mut random = || next_splitmix64_u64(&mut state);
        let inputs = direct_inputs(&mut random);
        let ready_at = now - chrono::Duration::seconds((random() % 86_400) as i64);
        let derivation_build = DerivationBuildId::now_v7();
        let architecture = architectures[index % architectures.len()];
        let job = PendingJob::Compute(PendingComputeJob {
            build_ram: None,
            derivation_build: Some(derivation_build),
            derivation: DerivationId::now_v7(),
            evaluation_id: EvaluationId::now_v7(),
            project_id: projects[index % NUMBER_OF_PROJECTS],
            job: BuildJob {
                build: BuildSpec {
                    build_id: derivation_build.to_string(),
                    drv_path: format!("/nix/store/{index:032}-package.drv"),
                    kind: BuildSpecKind::Build,
                    is_fixed_output: false,
                    outputs: Vec::new(),
                    timeout_secs: None,
                    max_silent_secs: None,
                    build_cores: None,
                    input_realisations: Vec::new(),
                    ..Default::default()
                },
                requirement: BuildRequirement {
                    architecture: architecture.into(),
                    required_features: Vec::new(),
                },
            }
            .into(),
            shared_direct_input_store_paths_with_probe_words_and_nar_sizes: inputs.into(),
            output_path_bloom_filter_probe_words_after_store_path_mapping: Default::default(),
            dependency_count: 0,
            critical_path_seconds: 0.0,
            chain: ChainRank::default(),
            closure_size: None,
            closure_size_already_stored: false,
            prefer_local_build: false,
            is_fixed_output: false,
            estimate,
            history_key: None,
            queued_at: ready_at,
            ready_at,
            rescore_count: 0,
            prioritized: false,
            build_request: false,
            ifd: false,
            pname: Some(format!("package-{index}")),
            substitute: false,
            verifying_keys: Vec::new(),
        });
        tracker.add_pending(build_job_key(derivation_build), job);
    }
    tracker
}

fn build_worker_store_path_bloom_filters(pool: &[[u64; 2]]) -> Vec<WorkerStorePathBloomFilter> {
    let stride = pool.len() / WORKER_DISTINCT_BLOOM_FILTER_CLONE_COUNT;
    (0..WORKER_DISTINCT_BLOOM_FILTER_CLONE_COUNT)
        .map(|template| {
            let mut filter = WorkerStorePathBloomFilter::new_for_store_path_count(
                STORE_PATHS_PER_WORKER_BLOOM_FILTER,
            );
            (0..STORE_PATHS_PER_WORKER_BLOOM_FILTER)
                .map(|offset| pool[(template * stride + offset) % pool.len()])
                .for_each(|words| filter.insert_probe_words_into_filter(words));
            filter
        })
        .collect()
}

fn build_worker_caps_for_arch(architecture: &str) -> WorkerCaps {
    WorkerCaps {
        architectures: vec![architecture.into()],
        protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
        capabilities: GradientCapabilities {
            build: true,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn rank_then_assign_next(
    tracker: &mut JobTracker,
    worker_id: &str,
    caps: &WorkerCaps,
    local_store: Option<&WorkerStorePathBloomFilter>,
    policy: &dyn ScoringPolicy,
    instance: &InstanceContext,
    higher_scoring_workers: &[HigherScoringWorker<'_>],
) -> Option<Assignment> {
    let mut ranked = tracker.rank_jobs_of_kind(
        worker_id,
        &ProjectAccess::AllProjects,
        Some(caps),
        local_store,
        &JobKind::Build,
        policy,
        instance,
        &[],
        higher_scoring_workers,
        1,
    );
    tracker.assign_next_passing_candidate(
        &mut ranked,
        Some(caps),
        local_store,
        higher_scoring_workers,
        policy,
        instance,
    )
}

struct ScaleTestRunRecord {
    total_requests_wall_clock_time: Duration,
    peak_allocated_bytes_above_pre_worker_filter_baseline: usize,
    assigned_job_ids: Vec<String>,
}

fn run_request_rounds_for_workers_and_return_elapsed_time_peak_allocation_growth_and_job_ids(
    worker_count: usize,
    requests_per_worker: usize,
    rank_builds: fn(&mut JobTracker),
) -> ScaleTestRunRecord {
    let pool = build_deterministic_store_path_probe_word_pair_pool();
    let mut tracker = create_job_tracker_with_50000_pending_builds(&pool);
    rank_builds(&mut tracker);
    let templates = build_worker_store_path_bloom_filters(&pool);
    let policy = policy_for(gradient_types::ScoringPolicy::ResourceAware);
    let instance = InstanceContext::default();
    let worker_ids: Vec<String> = (0..worker_count)
        .map(|index| format!("worker-{index}"))
        .collect();
    let caps: Vec<WorkerCaps> = (0..worker_count)
        .map(|index| {
            build_worker_caps_for_arch(
                SUPPORTED_BUILD_ARCHITECTURES[index % SUPPORTED_BUILD_ARCHITECTURES.len()],
            )
        })
        .collect();
    let mut assigned_job_ids = Vec::with_capacity(worker_count * requests_per_worker);

    let baseline = ALLOCATED_BYTE_COUNTING_ALLOCATOR
        .reset_peak_to_current_allocated_byte_count_and_return_baseline();
    let filters: Vec<WorkerStorePathBloomFilter> = (0..worker_count)
        .map(|index| templates[index % templates.len()].clone())
        .collect();
    let started = Instant::now();
    for _ in 0..requests_per_worker {
        for worker in 0..worker_count {
            let assignment = rank_then_assign_next(
                &mut tracker,
                &worker_ids[worker],
                &caps[worker],
                Some(&filters[worker]),
                &*policy,
                &instance,
                &[],
            );
            assigned_job_ids.extend(assignment.map(|a| a.job_id().to_owned()));
        }
    }
    let total_requests_wall_clock_time = started.elapsed();
    let peak = ALLOCATED_BYTE_COUNTING_ALLOCATOR
        .peak_allocated_bytes
        .load(Ordering::Relaxed);

    ScaleTestRunRecord {
        total_requests_wall_clock_time,
        peak_allocated_bytes_above_pre_worker_filter_baseline: peak.saturating_sub(baseline),
        assigned_job_ids,
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "53 random bits become a share between 0 and 1."
)]
fn assign_random_chain_priority(tracker: &mut JobTracker) {
    let state = Cell::new(3);
    tracker.rerank_pending_builds(|build| {
        let mut next = state.get();
        let share = (next_splitmix64_u64(&mut next) >> 11) as f64 / (1_u64 << 53) as f64;
        state.set(next);
        build.chain = ChainRank::of(share * 600.0, 600.0, 600.0);
    });
}

#[test]
fn fifty_thousand_pending_builds_with_two_hundred_bloom_filter_workers_stay_within_time_and_memory_budgets()
 {
    let _serial = TEST_ALLOCATION_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    run_worker_rounds_within_budget(|_| {});
}

#[test]
fn visible_builds_below_request_limit_are_returned_within_time() {
    let _serial = TEST_ALLOCATION_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    run_worker_rounds_within_budget(assign_random_chain_priority);

    let pool = build_deterministic_store_path_probe_word_pair_pool();
    let mut architectures = vec!["x86_64-linux"; 1_000];
    architectures[0] = "riscv64-linux";
    let mut tracker = create_job_tracker_with_pending_builds(
        &make_unreferenced_inputs(&pool),
        PENDING_BUILD_COUNT,
        &architectures,
        |_| BuildEstimate::default(),
    );
    assign_random_chain_priority(&mut tracker);
    let filter = build_worker_store_path_bloom_filters(&pool).swap_remove(0);
    let caps = build_worker_caps_for_arch("riscv64-linux");
    let policy = policy_for(gradient_types::ScoringPolicy::ResourceAware);
    let started = Instant::now();
    let assigned = (0..WORKER_COUNT)
        .filter_map(|_| {
            rank_then_assign_next(
                &mut tracker,
                "riscv-worker",
                &caps,
                Some(&filter),
                &*policy,
                &InstanceContext::default(),
                &[],
            )
        })
        .count();
    let elapsed = started.elapsed();

    assert_eq!(assigned, PENDING_BUILD_COUNT / architectures.len());
    assert!(
        elapsed < Duration::from_secs(60),
        "{WORKER_COUNT} requests of a worker with few visible builds took {elapsed:?}"
    );
}

fn run_worker_rounds_within_budget(rank_builds: fn(&mut JobTracker)) {
    let all_workers =
        run_request_rounds_for_workers_and_return_elapsed_time_peak_allocation_growth_and_job_ids(
            WORKER_COUNT,
            WORKER_ONE_JOB_REQUEST_ROUND_COUNT,
            rank_builds,
        );
    // A single worker can send the same number of requests as all 200 workers together. Both runs then keep the same decision log and the same assigned jobs. The extra Bloom filters alone create the memory difference.
    let one_worker =
        run_request_rounds_for_workers_and_return_elapsed_time_peak_allocation_growth_and_job_ids(
            1,
            WORKER_COUNT * WORKER_ONE_JOB_REQUEST_ROUND_COUNT,
            rank_builds,
        );

    let elapsed = all_workers.total_requests_wall_clock_time;
    assert!(
        elapsed < Duration::from_secs(60),
        "1000 requests took {elapsed:?}"
    );

    let growth = all_workers.peak_allocated_bytes_above_pre_worker_filter_baseline;
    let budget = WORKER_COUNT * WORKER_BLOOM_FILTER_BYTE_SIZE_FOR_100_000_PATHS + (96 << 20);
    assert!(
        growth < budget,
        "Peak allocation rose {growth} bytes above baseline. The budget was {budget} bytes."
    );

    let difference =
        growth.saturating_sub(one_worker.peak_allocated_bytes_above_pre_worker_filter_baseline);
    let total_filter_bytes = WORKER_COUNT * WORKER_BLOOM_FILTER_BYTE_SIZE_FOR_100_000_PATHS;
    let expected = (WORKER_COUNT - 1) * WORKER_BLOOM_FILTER_BYTE_SIZE_FOR_100_000_PATHS;
    assert!(
        difference.abs_diff(expected) <= total_filter_bytes / 10,
        "Memory use at 200 workers increased by {difference} bytes more than at 1 worker. The extra filters use {expected} bytes."
    );

    for run in [&all_workers, &one_worker] {
        assert_eq!(
            run.assigned_job_ids.len(),
            WORKER_COUNT * WORKER_ONE_JOB_REQUEST_ROUND_COUNT,
            "Only some requests received a job"
        );
    }

    let distinct: HashSet<&String> = all_workers.assigned_job_ids.iter().collect();
    assert_eq!(
        distinct.len(),
        all_workers.assigned_job_ids.len(),
        "Job assigned twice"
    );
}

const DISPATCH_PASS_PENDING_BUILD_COUNTS: [usize; 4] = [100, 1_000, 10_000, 50_000];
const DISPATCH_PASS_WORKER_COUNTS: [usize; 3] = [1, 8, 32];
const DISPATCH_PASS_REPETITIONS: usize = 7;

#[expect(
    clippy::cast_precision_loss,
    reason = "Random values become plausible build times and RAM sizes."
)]
fn build_estimate_with_history(random: u64) -> BuildEstimate {
    let build_secs = 10.0 + (random % 600) as f64;
    let ram_mb = 200.0 + ((random >> 16) % 8_000) as f64;
    BuildEstimate {
        ram: Some(LogCurve {
            at_reference: ram_mb.ln(),
            core_effect: CoreEffect::Exponent(0.2),
            spread: 0.3,
        }),
        build_time: Some(LogCurve {
            at_reference: (build_secs * 1000.0).ln(),
            core_effect: CoreEffect::Exponent(-0.6),
            spread: 0.4,
        }),
        output_nar_bytes: Some((random >> 32) % (512 << 20)),
        output_nar_bytes_known: true,
        own_samples: u32::try_from((random >> 8) % 6).unwrap_or_default(),
        ..BuildEstimate::default()
    }
}

fn build_worker_caps_with_metrics(architecture: &str) -> WorkerCaps {
    WorkerCaps {
        metrics: Some(WorkerMetricsView {
            cpu_count: 32,
            build_cores: 32,
            cpu_core_score: 1_500,
            ram_total_mb: 128_000,
            ram_free_mb: Some(96_000),
            ram_without_jobs_mb: Some(112_000),
            ram_without_jobs_mb_with_only_builds: Some(112_000),
            cpu_usage_pct: Some(40.0),
            disk_speed_mbps: Some(800.0),
            upload_speed_mbps: Some(100.0),
            download_speed_mbps: Some(500.0),
            running_builds: 4,
            assigned_build_job_count: 0,
            running_build_millicores: 0,
            ram_reserved_mb: 16_000,
            ram_reserved_unused_mb: None,
            ram_reserved_for_waiting_build_mb: 0,
            waiting_build_resources_free_seconds: None,
            waiting_build_reserved_millicores: 0,
            first_assignment_durations: None,
        }),
        ..build_worker_caps_for_arch(architecture)
    }
}

struct DispatchPassScenario {
    name: &'static str,
    scoring_policy: gradient_types::ScoringPolicy,
    job_architectures: &'static [&'static str],
    workers_send_bloom_filters: bool,
    inputs_have_references: bool,
    workers_wait_for_ram: bool,
}

struct DispatchPassMeasurement {
    elapsed: Duration,
    allocations: usize,
    assigned_job_ids: Vec<String>,
}

fn measure_one_request_per_worker(
    scenario: &DispatchPassScenario,
    pending_build_count: usize,
    worker_count: usize,
    pool: &[[u64; 2]],
    templates: &[WorkerStorePathBloomFilter],
) -> DispatchPassMeasurement {
    let direct_inputs = if scenario.inputs_have_references {
        make_referencing_inputs(pool)
    } else {
        make_unreferenced_inputs(pool)
    };
    let large_builds_left = Cell::new(match scenario.workers_wait_for_ram {
        true => worker_count,
        false => 0,
    });
    let large_build_ram_mb = 100_000;
    let mut tracker = create_job_tracker_with_pending_builds(
        &direct_inputs,
        pending_build_count,
        scenario.job_architectures,
        |random| match large_builds_left.get() {
            0 => build_estimate_with_history(random),
            left => {
                large_builds_left.set(left - 1);
                BuildEstimate::fixed(Some(large_build_ram_mb), Some(900_000), 1)
            }
        },
    );
    let policy = policy_for(scenario.scoring_policy);
    let instance = InstanceContext::default();
    let worker_ids: Vec<String> = (0..worker_count).map(|i| format!("worker-{i}")).collect();
    let mut caps = build_worker_caps_with_metrics("x86_64-linux");
    let filters: Vec<WorkerStorePathBloomFilter> = (0..worker_count)
        .map(|i| templates[i % templates.len()].clone())
        .collect();
    if scenario.workers_wait_for_ram {
        caps.metrics = caps.metrics.map(|metrics| WorkerMetricsView {
            ram_reserved_mb: 32_000,
            ..metrics
        });
        caps.job_end_resources = vec![ExpectedJobRelease {
            job_id: "running".into(),
            ram_mb: 4_000,
            cpu_millicores: 0,
            expected_end: Some(Instant::now() + Duration::from_secs(3_600)),
        }];
        tracker.rerank_pending_builds(|build| {
            if build.estimate.ram_mb(1) == Some(large_build_ram_mb) {
                build.chain.priority = 1.0;
            }
        });
        for (worker_id, filter) in worker_ids.iter().zip(&filters) {
            rank_then_assign_next(
                &mut tracker,
                worker_id,
                &caps,
                Some(filter),
                &*policy,
                &instance,
                &[],
            );
        }
    }
    let mut assigned_job_ids = Vec::with_capacity(worker_count);

    let allocations_before = ALLOCATED_BYTE_COUNTING_ALLOCATOR
        .allocation_count
        .load(Ordering::Relaxed);
    let higher_scoring_workers: Vec<HigherScoringWorker<'_>> = worker_ids
        .iter()
        .zip(&filters)
        .map(|(worker_id, filter)| HigherScoringWorker {
            worker_id: worker_id.clone(),
            authorized: ProjectAccess::AllProjects,
            caps: Some(caps.clone()),
            local_store: scenario.workers_send_bloom_filters.then_some(filter),
            available_build_slots: 1,
            time_until_free: None,
            expected_slot_releases: Vec::new(),
            available_ram_mb_now: None,
        })
        .collect();
    let started = Instant::now();
    for (index, (worker_id, filter)) in worker_ids.iter().zip(&filters).enumerate() {
        let assignment = rank_then_assign_next(
            &mut tracker,
            worker_id,
            &caps,
            scenario.workers_send_bloom_filters.then_some(filter),
            &*policy,
            &instance,
            &higher_scoring_workers[index + 1..],
        );
        let Some(assignment) = assignment else {
            continue;
        };
        let record = &assignment.assignment_record;
        assert_eq!(
            record.worker_context["ram_reserved_for_waiting_build_mb"] == 96_000,
            scenario.workers_wait_for_ram
        );
        assigned_job_ids.push(record.job_id.clone());
    }
    let elapsed = started.elapsed();
    let allocations = ALLOCATED_BYTE_COUNTING_ALLOCATOR
        .allocation_count
        .load(Ordering::Relaxed)
        - allocations_before;

    DispatchPassMeasurement {
        elapsed,
        allocations,
        assigned_job_ids,
    }
}

#[test]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
fn dispatch_pass_cost_by_pending_build_count_and_worker_count() {
    let scenarios = [
        DispatchPassScenario {
            name: "resource-aware",
            scoring_policy: gradient_types::ScoringPolicy::ResourceAware,
            job_architectures: &["x86_64-linux"],
            workers_send_bloom_filters: true,
            inputs_have_references: false,
            workers_wait_for_ram: false,
        },
        DispatchPassScenario {
            name: "resource-aware-without-bloom-filters",
            scoring_policy: gradient_types::ScoringPolicy::ResourceAware,
            job_architectures: &["x86_64-linux"],
            workers_send_bloom_filters: false,
            inputs_have_references: false,
            workers_wait_for_ram: false,
        },
        DispatchPassScenario {
            name: "resource-aware-with-references",
            scoring_policy: gradient_types::ScoringPolicy::ResourceAware,
            job_architectures: &["x86_64-linux"],
            workers_send_bloom_filters: true,
            inputs_have_references: true,
            workers_wait_for_ram: false,
        },
        DispatchPassScenario {
            name: "resource-aware-with-references-without-bloom-filters",
            scoring_policy: gradient_types::ScoringPolicy::ResourceAware,
            job_architectures: &["x86_64-linux"],
            workers_send_bloom_filters: false,
            inputs_have_references: true,
            workers_wait_for_ram: false,
        },
        DispatchPassScenario {
            name: "simple",
            scoring_policy: gradient_types::ScoringPolicy::Simple,
            job_architectures: &["x86_64-linux"],
            workers_send_bloom_filters: true,
            inputs_have_references: false,
            workers_wait_for_ram: false,
        },
        DispatchPassScenario {
            name: "resource-aware-three-quarters-other-architecture",
            scoring_policy: gradient_types::ScoringPolicy::ResourceAware,
            job_architectures: &[
                "aarch64-linux",
                "aarch64-linux",
                "aarch64-linux",
                "x86_64-linux",
            ],
            workers_send_bloom_filters: true,
            inputs_have_references: false,
            workers_wait_for_ram: false,
        },
        DispatchPassScenario {
            name: "resource-aware-with-waiting-builds",
            scoring_policy: gradient_types::ScoringPolicy::ResourceAware,
            job_architectures: &["x86_64-linux"],
            workers_send_bloom_filters: true,
            inputs_have_references: false,
            workers_wait_for_ram: true,
        },
    ];
    let pool = build_deterministic_store_path_probe_word_pair_pool();
    let templates = build_worker_store_path_bloom_filters(&pool);
    println!(
        "scenario pending workers min_us median_us ns_per_scored_pair allocations_per_request"
    );
    for scenario in &scenarios {
        for pending in DISPATCH_PASS_PENDING_BUILD_COUNTS {
            for workers in DISPATCH_PASS_WORKER_COUNTS {
                let mut runs: Vec<DispatchPassMeasurement> = (0..DISPATCH_PASS_REPETITIONS)
                    .map(|_| {
                        measure_one_request_per_worker(
                            scenario, pending, workers, &pool, &templates,
                        )
                    })
                    .collect();
                runs.sort_by_key(|run| run.elapsed);
                let visible = pending
                    * scenario
                        .job_architectures
                        .iter()
                        .filter(|a| **a == "x86_64-linux")
                        .count()
                    / scenario.job_architectures.len();
                assert!(
                    runs.iter()
                        .all(|run| run.assigned_job_ids.len() == workers.min(visible))
                );
                let scored_pairs = workers * visible.min(MAX_SCORED_JOBS_PER_REQUEST);
                let min = runs[0].elapsed;
                let median = runs[runs.len() / 2].elapsed;
                println!(
                    "{} {pending} {workers} {} {} {} {}",
                    scenario.name,
                    min.as_micros(),
                    median.as_micros(),
                    min.as_nanos() / u128::try_from(scored_pairs).unwrap_or(1),
                    runs[0].allocations / workers,
                );
            }
        }
    }
}

#[test]
fn a_fill_pass_costs_the_same_with_five_thousand_and_fifty_thousand_pending_builds() {
    let _serial = TEST_ALLOCATION_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let pool = build_deterministic_store_path_probe_word_pair_pool();
    let templates = build_worker_store_path_bloom_filters(&pool);
    for inputs_have_references in [false, true] {
        let scenario = DispatchPassScenario {
            name: if inputs_have_references {
                "resource-aware-with-references"
            } else {
                "resource-aware"
            },
            scoring_policy: gradient_types::ScoringPolicy::ResourceAware,
            job_architectures: &["x86_64-linux"],
            workers_send_bloom_filters: true,
            inputs_have_references,
            workers_wait_for_ram: false,
        };
        let fastest_fill_pass = |pending_build_count| {
            (0..3)
                .map(|_| {
                    let pass = measure_one_request_per_worker(
                        &scenario,
                        pending_build_count,
                        16,
                        &pool,
                        &templates,
                    );
                    assert_eq!(pass.assigned_job_ids.len(), 16);
                    pass.elapsed
                })
                .min()
                .unwrap()
        };

        let small = fastest_fill_pass(5_000);
        let large = fastest_fill_pass(50_000);

        assert!(
            large.as_secs_f64() <= 3.0 * small.as_secs_f64(),
            "{}: a fill pass took {small:?} at 5,000 and {large:?} at 50,000 pending builds",
            scenario.name
        );
    }
}

#[test]
fn waiting_large_build_per_worker_stays_within_dispatch_time_limit() {
    let _serial = TEST_ALLOCATION_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let pool = build_deterministic_store_path_probe_word_pair_pool();
    let templates = build_worker_store_path_bloom_filters(&pool);
    let [without_waiting, with_waiting] = [false, true].map(|workers_wait_for_ram| {
        let scenario = DispatchPassScenario {
            name: "resource-aware",
            scoring_policy: gradient_types::ScoringPolicy::ResourceAware,
            job_architectures: &["x86_64-linux"],
            workers_send_bloom_filters: true,
            inputs_have_references: false,
            workers_wait_for_ram,
        };
        (0..5)
            .map(|_| {
                let pass = measure_one_request_per_worker(&scenario, 5_000, 16, &pool, &templates);
                assert_eq!(pass.assigned_job_ids.len(), 16);
                pass.elapsed
            })
            .min()
            .unwrap()
    });

    assert!(
        with_waiting.as_secs_f64() <= 4.0 * without_waiting.as_secs_f64(),
        "16 build requests took {with_waiting:?} with a waiting large build on each worker and {without_waiting:?} without one"
    );
}

#[test]
fn the_closure_statement_binds_no_derivation_the_worker_already_holds() {
    let _serial = TEST_ALLOCATION_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime builds");
    runtime.block_on(async {
        use std::sync::Arc;

        use gradient_entity::derivation_build::BuildStatus;
        use gradient_entity::evaluation::EvaluationStatus;
        use gradient_fixtures::shape::shape;
        use gradient_pool::WorkerProfile;
        use gradient_scheduler::jobs::AssignmentMessage;
        use gradient_scheduler::{ConnectionFacts, Scheduler};
        use gradient_test_support::state::TestState;
        use gradient_wire::types::BuildStage;
        use gradient_wire::worker_store_path_bloom_filter::decode_store_path_hash_into_two_u64_words;

        const DEPENDENCY_COUNT: usize = 1_992;
        const BATCH_SIZE: usize = 8;
        const LACKING_DRV_COUNT: usize = 10;

        let evaluation = EvaluationId::now_v7();
        let dep_paths: Vec<String> = (0..DEPENDENCY_COUNT)
            .map(|i| format!("/nix/store/{i:0>32}-dep{i}.drv"))
            .collect();
        let build_paths: Vec<String> = (0..BATCH_SIZE)
            .map(|i| format!("/nix/store/3{i:0>31}-build{i}.drv"))
            .collect();

        let mut fixture = shape()
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Building);
        for (i, path) in dep_paths.iter().enumerate() {
            fixture = fixture
                .derivation(path)
                .inputs_recorded()
                .input_source(&format!("/nix/store/2{i:0>31}-src{i}"));
            if i > 0 {
                fixture = fixture.depends_on(&dep_paths[i - 1]);
            }
            if i + 1 == DEPENDENCY_COUNT {
                fixture = fixture
                    .probed()
                    .drv_cached()
                    .job()
                    .output(&format!("1{i:0>31}"))
                    .build_status(BuildStatus::Completed)
                    .cached_output(path);
            }
        }
        let tip = dep_paths.last().expect("dependency chain is non-empty");
        for (i, path) in build_paths.iter().enumerate() {
            fixture = fixture
                .derivation(path)
                .inputs_recorded()
                .probed()
                .drv_cached()
                .entry_point(&format!("packages.x86_64-linux.build{i}"))
                .job()
                .output(&format!("4{i:0>31}"))
                .depends_on(tip)
                .build_status(BuildStatus::Queued);
        }

        let db = fixture.into_database().await;
        let project_id = db.project_of(evaluation).await;
        let bound_counts: Arc<Mutex<Vec<(usize, usize)>>> = Arc::default();
        let recorded = Arc::clone(&bound_counts);
        let mut counted = db.connection();
        counted.set_metric_callback(move |info| {
            if !info.statement.sql.contains("path_closure") {
                return;
            }
            let lengths: Vec<usize> = info
                .statement
                .values
                .iter()
                .flat_map(|values| &values.0)
                .filter_map(|value| match value {
                    sea_orm::Value::Array(_, Some(items)) => Some(items.len()),
                    _ => None,
                })
                .collect();
            if lengths.len() >= 2 {
                recorded
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((lengths[0], lengths[1]));
            }
        });

        let state = TestState::new()
            .worker_db(counted.clone())
            .web_db(counted.clone())
            .cache_db(counted)
            .build();
        let writer = state
            .graph
            .spawn(state.db(), None, None)
            .await
            .expect("graph writer starts");
        gradient_db::scheduling::dependency_graph_load::load_in_flight_evaluations(
            &state.db().worker_db,
            &state.db().memory.derivation_dependencies,
        )
        .await
        .expect("dependency graph loads");

        let scheduler = Scheduler::new(Arc::clone(&state));
        let core = scheduler
            .spawn_core(None)
            .await
            .expect("scheduler core starts");
        let (port, _signals) =
            tokio::sync::mpsc::unbounded_channel::<gradient_pool::session_port::SessionSignal>();
        let (assignment_tx, mut assignment_rx) = tokio::sync::mpsc::unbounded_channel();
        scheduler
            .register_worker(
                "w1",
                GradientCapabilities {
                    build: true,
                    ..Default::default()
                },
                ProjectAccess::AllProjects,
                Arc::new(port),
                ConnectionFacts {
                    reclaims_jobs: false,
                    protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
                    ..Default::default()
                },
                assignment_tx,
            )
            .await
            .expect("worker registers");
        scheduler
            .update_worker_capabilities(
                "w1",
                WorkerProfile {
                    architectures: vec!["x86_64-linux".into()],
                    max_concurrent_builds: u32::try_from(BATCH_SIZE).unwrap_or(8),
                    ..Default::default()
                },
            )
            .await;

        let held_drv_probe_words: Vec<[u64; 2]> = dep_paths[..DEPENDENCY_COUNT - LACKING_DRV_COUNT]
            .iter()
            .map(|path| {
                let hash = path
                    .strip_prefix("/nix/store/")
                    .and_then(|rest| rest.split_once('-'))
                    .map(|(hash, _)| hash)
                    .expect("store path hash");
                decode_store_path_hash_into_two_u64_words(hash).expect("valid nix base32 hash")
            })
            .collect();
        scheduler
            .enter_build_stage("w1", "warmup", BuildStage::Build, held_drv_probe_words)
            .await;
        scheduler.counts().await.expect("scheduler counts");

        let now = gradient_types::now();
        for (i, path) in build_paths.iter().enumerate() {
            let derivation = db.id_of(path).await;
            let derivation_build = db
                .texts(&format!(
                    "SELECT id::text FROM derivation_build WHERE derivation = '{derivation}'"
                ))
                .await[0]
                .parse()
                .map(DerivationBuildId::new)
                .expect("derivation_build id");
            scheduler
                .enqueue_build_job(
                    build_job_key(derivation_build),
                    PendingComputeJob {
                        build_ram: None,
                        derivation_build: Some(derivation_build),
                        derivation,
                        evaluation_id: evaluation,
                        project_id,
                        job: BuildJob {
                            build: BuildSpec {
                                build_id: derivation_build.to_string(),
                                drv_path: path.clone(),
                                kind: BuildSpecKind::Build,
                                is_fixed_output: false,
                                outputs: Vec::new(),
                                timeout_secs: None,
                                max_silent_secs: None,
                                build_cores: None,
                                input_realisations: Vec::new(),
                                ..Default::default()
                            },
                            requirement: BuildRequirement {
                                architecture: "x86_64-linux".into(),
                                required_features: Vec::new(),
                            },
                        }
                        .into(),
                        shared_direct_input_store_paths_with_probe_words_and_nar_sizes:
                            Default::default(),
                        output_path_bloom_filter_probe_words_after_store_path_mapping:
                            Default::default(),
                        dependency_count: 1,
                        critical_path_seconds: 0.0,
                        chain: ChainRank::default(),
                        closure_size: None,
                        closure_size_already_stored: false,
                        prefer_local_build: false,
                        is_fixed_output: false,
                        estimate: BuildEstimate::default(),
                        history_key: None,
                        queued_at: now,
                        ready_at: now,
                        rescore_count: 0,
                        prioritized: false,
                        build_request: false,
                        ifd: false,
                        pname: Some(format!("build-{i}")),
                        substitute: false,
                        verifying_keys: Vec::new(),
                    },
                )
                .await
                .expect("build enqueues");
        }

        scheduler
            .update_job_limit("w1", JobKind::Build, u32::try_from(BATCH_SIZE).unwrap_or(8))
            .await;
        let mut picked: Vec<Assignment> = Vec::with_capacity(BATCH_SIZE);
        while picked.len() < BATCH_SIZE {
            let message = tokio::time::timeout(Duration::from_secs(10), assignment_rx.recv())
                .await
                .expect("the fill assigns every build within 10 s")
                .expect("the assignment channel stays open");
            if let AssignmentMessage::JobAssignment(assignment) = message {
                picked.push(assignment);
            }
        }

        let claimed = scheduler.claim_assignments_for_worker("w1", picked).await;
        assert_eq!(claimed.len(), BATCH_SIZE);

        let statements = bound_counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert!(
            !statements.is_empty(),
            "expected at least one path_closure query"
        );
        for (batch_size, source_read_ids) in statements {
            assert_eq!(batch_size, BATCH_SIZE);
            assert!(
                source_read_ids <= batch_size + LACKING_DRV_COUNT,
                "expected at most {} source-read derivation ids, got {source_read_ids}",
                batch_size + LACKING_DRV_COUNT
            );
        }

        core.stop(None);
        writer.stop(None);
        db.finish().await;
    });
}

fn measure_fill_duration(
    pending_build_count: usize,
    pool: &[[u64; 2]],
    filter: &WorkerStorePathBloomFilter,
) -> Duration {
    let mut tracker = create_job_tracker_with_pending_builds(
        &make_unreferenced_inputs(pool),
        pending_build_count,
        &["x86_64-linux"],
        build_estimate_with_history,
    );
    let caps = build_worker_caps_with_metrics("x86_64-linux");
    let policy = policy_for(gradient_types::ScoringPolicy::ResourceAware);
    let instance = InstanceContext::default();
    let started = Instant::now();
    for _ in 0..1_000 {
        let mut ranked = tracker.rank_jobs_of_kind(
            "worker-0",
            &ProjectAccess::AllProjects,
            Some(&caps),
            Some(filter),
            &JobKind::Build,
            &*policy,
            &instance,
            &[],
            &[],
            1,
        );
        let assigned = tracker.assign_next_passing_candidate(
            &mut ranked,
            Some(&caps),
            Some(filter),
            &[],
            &*policy,
            &instance,
        );
        assert!(assigned.is_some(), "a pending build is available to assign");
    }
    started.elapsed()
}

#[test]
fn a_fill_with_one_free_slot_scores_a_bounded_window() {
    let _serial = TEST_ALLOCATION_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let pool = build_deterministic_store_path_probe_word_pair_pool();
    let filter = build_worker_store_path_bloom_filters(&pool).swap_remove(0);
    let caps = build_worker_caps_with_metrics("x86_64-linux");
    let policy = policy_for(gradient_types::ScoringPolicy::ResourceAware);
    let instance = InstanceContext::default();

    let mut plain = create_job_tracker_with_pending_builds(
        &make_unreferenced_inputs(&pool),
        20_000,
        &["x86_64-linux"],
        build_estimate_with_history,
    );
    let one_slot_plain = plain.rank_jobs_of_kind(
        "worker-0",
        &ProjectAccess::AllProjects,
        Some(&caps),
        Some(&filter),
        &JobKind::Build,
        &*policy,
        &instance,
        &[],
        &[],
        1,
    );
    assert!(
        one_slot_plain.scored_pending_jobs() <= SCORED_JOBS_PER_FREE_SLOT,
        "one free slot scored {} candidates without chain-priority builds",
        one_slot_plain.scored_pending_jobs()
    );
    let eight_slots_plain = plain.rank_jobs_of_kind(
        "worker-0",
        &ProjectAccess::AllProjects,
        Some(&caps),
        Some(&filter),
        &JobKind::Build,
        &*policy,
        &instance,
        &[],
        &[],
        8,
    );
    assert!(
        eight_slots_plain.scored_pending_jobs() <= MAX_SCORED_JOBS_PER_REQUEST,
        "eight free slots scored {} candidates",
        eight_slots_plain.scored_pending_jobs()
    );

    let chain_priority_builds = 10_usize;
    let remaining_chain = Cell::new(chain_priority_builds);
    plain.rerank_pending_builds(|build| {
        let left = remaining_chain.get();
        if left > 0 {
            build.chain = ChainRank::of(600.0, 600.0, 600.0);
            remaining_chain.set(left - 1);
        }
    });
    let one_slot_with_chain = plain.rank_jobs_of_kind(
        "worker-0",
        &ProjectAccess::AllProjects,
        Some(&caps),
        Some(&filter),
        &JobKind::Build,
        &*policy,
        &instance,
        &[],
        &[],
        1,
    );
    assert!(
        one_slot_with_chain.scored_pending_jobs()
            <= SCORED_JOBS_PER_FREE_SLOT + chain_priority_builds,
        "one free slot scored {} candidates with {chain_priority_builds} chain-priority builds",
        one_slot_with_chain.scored_pending_jobs()
    );
    let eight_slots_with_chain = plain.rank_jobs_of_kind(
        "worker-0",
        &ProjectAccess::AllProjects,
        Some(&caps),
        Some(&filter),
        &JobKind::Build,
        &*policy,
        &instance,
        &[],
        &[],
        8,
    );
    assert!(
        eight_slots_with_chain.scored_pending_jobs() <= MAX_SCORED_JOBS_PER_REQUEST,
        "eight free slots scored {} candidates with {chain_priority_builds} chain-priority builds",
        eight_slots_with_chain.scored_pending_jobs()
    );

    let mut small = Duration::MAX;
    let mut large = Duration::MAX;
    for _ in 0..3 {
        small = small.min(measure_fill_duration(2_000, &pool, &filter));
        large = large.min(measure_fill_duration(20_000, &pool, &filter));
    }
    assert!(
        large.as_secs_f64() <= 1.5 * small.as_secs_f64(),
        "1,000 one-slot fills took {small:?} at 2,000 and {large:?} at 20,000 pending builds"
    );
}
