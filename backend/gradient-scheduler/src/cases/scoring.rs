/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};

use chrono::{Duration, NaiveDateTime, Timelike};
use futures::StreamExt;
use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::{AttemptFailureReason, AttemptOutcome};
use gradient_entity::dispatched_job::DispatchedJobOutcome;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{DispatchedJobId, EvaluationId};
use gradient_entity::worker_registration;
use gradient_fixtures::shape::shape;
use gradient_pool::score::context::{ScoredBuild, ScoredJob, WorkerMetricsView};
use gradient_pool::score::rule::{CandidateEstimate, JobContext, WorkerContext};
use gradient_pool::score::rules::estimated_time::{Fallback, TimeEstimate};
use gradient_pool::score::weights::REFERENCE_CORES;
use gradient_pool::score::{
    BuildEstimate, InstanceContext, ScoreBreakdown, StorageTransferCost, Windowed,
};
use gradient_storage::NarStore;
use gradient_storage::disk_speed_limited_store::{
    DiskSpeedLimitedStore, half_compressible_bytes, store_zstd_nar, time_worker_download,
    time_worker_upload_commit,
};
use gradient_wire::types::{BuildFailureKind, BuildMetrics, FlakeStep, JobKind, JobPhase};

use super::{
    A, A_OUT, B, B_OUT, C, C_OUT, CaseShapes, D, D_OUT, N, N_OUT, SchedulerCase, ago, attr_of,
    build_output, failure, is_recent, output_nar, span, w_all,
};

const W1: &str = "w1";
const W2: &str = "w2";
const DAY: i64 = 86_400;

#[tokio::test]
async fn m06_instance_windows_take_rows_at_the_boundary_and_wait_from_ready_at() {
    let now = whole_second_now();
    let before = |secs: i64| now - Duration::seconds(secs);
    let mut seed = shape()
        .one(EvaluationId::now_v7(), A, A_OUT)
        .open_assignment()
        .dispatched_at(before(540))
        .ready_at(before(600))
        .claim_window(1, 10_485_760, 2)
        .closed(DispatchedJobOutcome::Abandoned, before(480))
        .eval_assignment()
        .dispatched_at(before(540))
        .ready_at(before(600))
        .claim_window(9, 9_437_184_000, 9)
        .closed(DispatchedJobOutcome::Abandoned, before(480));
    for (age, peak) in [
        (300, 100),
        (301, 300),
        (3600, 500),
        (DAY - 1, 700),
        (DAY + 1, 9000),
    ] {
        seed = seed.derivation_metric(move |m| {
            m.peak_ram_mb = Some(peak);
            m.created_at = before(age);
        });
    }
    let case = SchedulerCase::start(seed).await;

    let context = case.instance_context(now).await;
    assert_eq!(
        context.peak_ram_mb,
        windowed(100.0, 300.0, 400.0),
        "after 1: peak_ram"
    );
    assert_eq!(
        context.completed,
        windowed(1.0, 3.0, 4.0),
        "after 1: completed"
    );
    assert_eq!(
        (
            context.wait_secs.w1h,
            context.nar_size_mb.w1h,
            context.missing_paths.w1h,
            context.dependency_cnt.w1h,
        ),
        (Some(60.0), Some(10.0), Some(1.0), Some(2.0)),
        "after 1: wait_secs, nar_size_mb, missing_paths, dependency_cnt of w1h"
    );

    case.finish().await;
}

#[tokio::test]
async fn m12_an_instance_without_rows_has_empty_windows_and_zero_completed() {
    let now = whole_second_now();
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;

    let context = case.instance_context(now).await;
    assert_eq!(
        (
            context.peak_ram_mb,
            context.wait_secs,
            context.nar_size_mb,
            context.missing_paths,
            context.dependency_cnt,
        ),
        (
            Windowed::default(),
            Windowed::default(),
            Windowed::default(),
            Windowed::default(),
            Windowed::default(),
        ),
        "after 1: windowed values"
    );
    assert_eq!(
        context.completed,
        windowed(0.0, 0.0, 0.0),
        "after 1: completed"
    );

    case.finish().await;
}

#[tokio::test]
async fn m07_eval_history_takes_the_p95_rss_and_the_fetch_median_per_task() {
    let now = whole_second_now();
    let before = |secs: i64| now - Duration::seconds(secs);
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let mut seed = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Completed);
    for (age, fetch_ms) in [(3600, 900), (2700, 1000), (1800, 4000)] {
        seed = seed
            .eval_assignment()
            .dispatched_at(before(age))
            .closed(DispatchedJobOutcome::Completed, before(age - 600))
            .worker_elapsed_ms(1500)
            .phase(JobPhase::Fetch.as_i16(), 0, fetch_ms);
    }
    for (age, rss) in (0..=20)
        .map(|i| (60 * (i + 1), 100 + i))
        .chain([(25 * 3600, 9000)])
    {
        seed = seed
            .evaluation(EvaluationId::now_v7())
            .same_task_as(e1)
            .evaluation_status(EvaluationStatus::Completed)
            .evaluation_metric(move |m| {
                m.peak_rss_mb = rss;
                m.created_at = before(age);
            });
    }
    let seed = seed
        .evaluation(e2)
        .evaluation_status(EvaluationStatus::Completed);
    let case = SchedulerCase::start(seed).await;
    let (t1, t2) = (case.db.task_of(e1).await, case.db.task_of(e2).await);

    let history = case.eval_history(now).await;
    let steps = [FlakeStep::FetchFlake];
    let own = history.for_job(t1, &steps);
    assert_eq!(
        (
            own.ram_mb(REFERENCE_CORES),
            own.build_ms(REFERENCE_CORES).map(f64::round),
            own.own_samples > 0,
        ),
        (Some(119), Some(1000.0), true),
        "after 1: result[T1].peak_rss_p95, fetch_median"
    );
    let other = history.for_job(t2, &steps);
    assert_eq!(
        (
            other.ram_mb(REFERENCE_CORES),
            other.build_ms(REFERENCE_CORES).map(f64::round),
            other.own_samples,
        ),
        (None, Some(1000.0), 0),
        "after 1: result[T2].peak_rss_p95, fetch_median of the task with runs"
    );

    case.finish().await;
}

struct TransferSpans {
    phase: JobPhase,
    first_seq: i32,
    count: i32,
    paths: i32,
    bytes: i64,
    millis: i64,
    age: Duration,
}

impl TransferSpans {
    fn insert(&self, job: uuid::Uuid, now: NaiveDateTime) -> String {
        format!(
            "INSERT INTO dispatched_job_phase \
             (id, dispatched_job, seq, phase, start_ms, end_ms, paths, bytes, created_at) \
             SELECT gen_random_uuid(), '{job}', {first_seq} + s, {phase}, 0, {millis}, {paths}, \
             {bytes}, '{at}'::timestamp FROM generate_series(0, {count} - 1) s",
            first_seq = self.first_seq,
            phase = self.phase.as_i16(),
            millis = self.millis,
            paths = self.paths,
            bytes = self.bytes,
            at = now - self.age,
            count = self.count,
        )
    }
}

#[tokio::test]
async fn m17_transfer_costs_take_the_median_fixed_part_and_slope_of_recent_spans() {
    let now = whole_second_now();
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let job = uuid::Uuid::now_v7();
    case.db
        .execute(&format!(
            "INSERT INTO dispatched_job (id, kind, evaluation_id, project, worker_id, queued_at, \
             dispatched_at, score_breakdown, worker_context, job_context, created_at) \
             VALUES ('{job}', 1, gen_random_uuid(), gen_random_uuid(), '{W1}', '{now}', '{now}', \
             '{{}}', '{{}}', '{{}}', '{now}')"
        ))
        .await;
    let recent = Duration::hours(1);
    let rows = |phase, first_seq, count, paths, bytes, millis, age| TransferSpans {
        phase,
        first_seq,
        count,
        paths,
        bytes,
        millis,
        age,
    };
    for spans in [
        rows(JobPhase::NarPush, 0, 25, 1, 1_000, 200, recent),
        rows(JobPhase::SubstituteFetch, 300, 25, 4, 1_000, 200, recent),
        rows(
            JobPhase::SubstituteFetch,
            400,
            25,
            2,
            20_000_000,
            500,
            recent,
        ),
        rows(JobPhase::NarPush, 500, 5, 1, 1_000, 30_000, recent),
        rows(JobPhase::SubstituteFetch, 700, 5, 4, 1_000, 20_000, recent),
        rows(
            JobPhase::SubstituteFetch,
            800,
            5,
            2,
            20_000_000,
            50_000,
            recent,
        ),
    ] {
        case.db.execute(&spans.insert(job, now)).await;
    }

    let context = case.instance_context(now).await;
    let upload = context.upload_cost;
    let substitute = context.substitute_cost.expect("enough substitute spans");
    let close = |actual: f64, expected: f64| (actual - expected).abs() < 1e-9;
    assert!(
        upload.fixed_secs.is_some_and(|secs| close(secs, 0.2)),
        "upload: {upload:?}"
    );
    assert!(
        close(substitute.per_path_secs, 0.05) && close(substitute.secs_per_mb, 0.02),
        "substitute: {substitute:?}"
    );

    case.db
        .execute(&format!(
            "DELETE FROM dispatched_job_phase WHERE dispatched_job = '{job}' \
             AND (seq BETWEEN 0 AND 10 OR seq BETWEEN 419 AND 424 OR seq BETWEEN 800 AND 804)"
        ))
        .await;
    let context = case.instance_context(now).await;
    assert_eq!(
        context.upload_cost.fixed_secs, None,
        "19 small upload spans are below the minimum"
    );
    assert_eq!(
        context.substitute_cost, None,
        "19 large substitute spans are below the minimum"
    );

    case.finish().await;
}

struct MeasuredTransfer {
    started_ms: i64,
    elapsed_ms: i64,
    nar_bytes: i64,
    stored_bytes: i64,
    paths: u32,
}

struct MeasuredTransferRuns {
    history_alone: Vec<MeasuredTransfer>,
    history_beside_seven: Vec<MeasuredTransfer>,
    history_beside_eight: Vec<MeasuredTransfer>,
    history_small: Vec<MeasuredTransfer>,
    estimated_alone: Vec<MeasuredTransfer>,
    estimated_beside_eight: Vec<MeasuredTransfer>,
}

const HISTORY_SMALLER_NAR_BYTES: usize = 3_000_000;
const HISTORY_LARGER_NAR_BYTES: usize = 4_000_000;
const ESTIMATED_NAR_BYTES: usize = 16_000_000;
const SMALL_NAR_BYTES: usize = 20_000;
const COMPRESS_BEFORE_PUSH_MS: i64 = 3_000;

fn whole_millis(elapsed: std::time::Duration) -> i64 {
    i64::try_from(elapsed.as_millis()).expect("a measured upload time fits in i64 milliseconds")
}

async fn upload_together(
    store: &NarStore,
    origin: tokio::time::Instant,
    first_seed: u64,
    count: u64,
    nar_bytes: usize,
) -> Vec<MeasuredTransfer> {
    let nars: Vec<(String, Vec<u8>)> = (first_seed..first_seed + count)
        .map(|seed| {
            (
                format!("{seed:032}"),
                half_compressible_bytes(nar_bytes, seed),
            )
        })
        .collect();
    let started_ms = whole_millis(origin.elapsed());
    let timings = futures::future::join_all(
        nars.iter()
            .map(|(hash, nar)| time_worker_upload_commit(store, hash, nar)),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    timings
        .into_iter()
        .map(|(elapsed, stored_bytes)| MeasuredTransfer {
            started_ms,
            elapsed_ms: whole_millis(elapsed),
            nar_bytes: nar_bytes as i64,
            stored_bytes: stored_bytes as i64,
            paths: 1,
        })
        .collect()
}

async fn upload_one_after_another(
    store: &NarStore,
    origin: tokio::time::Instant,
    first_seed: u64,
    count: u64,
    nar_bytes: usize,
) -> Vec<MeasuredTransfer> {
    let mut uploads = Vec::new();
    for seed in first_seed..first_seed + count {
        uploads.extend(upload_together(store, origin, seed, 1, nar_bytes).await);
    }
    uploads
}

fn measure_uploads_on_one_slow_disk() -> MeasuredTransferRuns {
    std::thread::spawn(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("a paused runtime")
            .block_on(async {
                let store = NarStore::over(std::sync::Arc::new(DiskSpeedLimitedStore::new(
                    1_000_000.0,
                    std::time::Duration::from_secs(1),
                )));
                let origin = tokio::time::Instant::now();
                let mut history_alone =
                    upload_one_after_another(&store, origin, 1, 3, HISTORY_SMALLER_NAR_BYTES).await;
                history_alone.extend(
                    upload_one_after_another(&store, origin, 10, 3, HISTORY_LARGER_NAR_BYTES).await,
                );
                MeasuredTransferRuns {
                    history_alone,
                    history_beside_seven: upload_together(
                        &store,
                        origin,
                        100,
                        8,
                        HISTORY_SMALLER_NAR_BYTES,
                    )
                    .await,
                    history_beside_eight: upload_together(
                        &store,
                        origin,
                        200,
                        9,
                        HISTORY_LARGER_NAR_BYTES,
                    )
                    .await,
                    history_small: upload_one_after_another(
                        &store,
                        origin,
                        300,
                        25,
                        SMALL_NAR_BYTES,
                    )
                    .await,
                    estimated_alone: upload_one_after_another(
                        &store,
                        origin,
                        400,
                        2,
                        ESTIMATED_NAR_BYTES,
                    )
                    .await,
                    estimated_beside_eight: upload_together(
                        &store,
                        origin,
                        500,
                        9,
                        ESTIMATED_NAR_BYTES,
                    )
                    .await,
                }
            })
    })
    .join()
    .expect("the upload measurement thread")
}

async fn insert_measured_transfer(
    case: &SchedulerCase,
    transfer: &MeasuredTransfer,
    history_started: NaiveDateTime,
    phase: JobPhase,
) {
    let job = uuid::Uuid::now_v7();
    let finished =
        history_started + Duration::milliseconds(transfer.started_ms + transfer.elapsed_ms);
    let elapsed = COMPRESS_BEFORE_PUSH_MS + transfer.elapsed_ms;
    case.db
        .execute(&format!(
            "INSERT INTO dispatched_job (id, kind, evaluation_id, project, worker_id, queued_at, \
             dispatched_at, score_breakdown, worker_context, job_context, created_at, finished_at, \
             outcome, worker_elapsed_ms) \
             VALUES ('{job}', 1, gen_random_uuid(), gen_random_uuid(), '{W1}', '{finished}', \
             '{finished}', '{{}}', '{{}}', '{{}}', '{finished}', '{finished}', 0, {elapsed})",
        ))
        .await;
    let parent_seq = if phase == JobPhase::NarPush {
        case.db
            .execute(&format!(
                "INSERT INTO dispatched_job_phase \
                 (id, dispatched_job, seq, parent_seq, phase, start_ms, end_ms, paths, bytes, created_at) \
                 VALUES (gen_random_uuid(), '{job}', 0, NULL, {compress}, 0, {elapsed}, 1, {nar}, '{finished}')",
                compress = JobPhase::Compress.as_i16(),
                nar = transfer.nar_bytes,
            ))
            .await;
        "0"
    } else {
        "NULL"
    };
    case.db
        .execute(&format!(
            "INSERT INTO dispatched_job_phase \
             (id, dispatched_job, seq, parent_seq, phase, start_ms, end_ms, paths, bytes, created_at) \
             VALUES (gen_random_uuid(), '{job}', 1, {parent_seq}, {phase}, {COMPRESS_BEFORE_PUSH_MS}, {elapsed}, {paths}, {stored}, '{finished}')",
            phase = phase.as_i16(),
            stored = transfer.stored_bytes,
            paths = transfer.paths,
        ))
        .await;
}

fn upload_estimate(
    instance: &InstanceContext,
    worker: &WorkerContext<'_>,
    nar_bytes: u64,
    outputs_present: bool,
) -> TimeEstimate {
    let estimate = BuildEstimate {
        output_nar_bytes: Some(nar_bytes),
        output_nar_bytes_known: true,
        ..BuildEstimate::default()
    };
    let job = ScoredJob::new_build(
        "j",
        gradient_types::ids::ProjectId::now_v7(),
        ScoredBuild {
            architecture: "x86_64-linux",
            estimate: &estimate,
            ..Default::default()
        },
    );
    let context = JobContext {
        job: &job,
        outputs_present,
        ..Default::default()
    };
    CandidateEstimate::new(&context, worker, instance).time
}

fn mean_secs(uploads: &[&MeasuredTransfer]) -> f64 {
    uploads.iter().map(|u| u.elapsed_ms as f64).sum::<f64>() / uploads.len() as f64 / 1000.0
}

fn assert_within_a_quarter(actual: f64, estimate: f64, what: &str) {
    assert!(
        (0.8..=1.25).contains(&(actual / estimate)),
        "{what}: measured {actual:.2} s, estimated {estimate:.2} s"
    );
}

async fn learned_from_history(
    history: &[&MeasuredTransfer],
    age: Duration,
    phase: JobPhase,
) -> (SchedulerCase, InstanceContext) {
    let now = whole_second_now();
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let history_ms = history
        .iter()
        .map(|t| t.started_ms + t.elapsed_ms)
        .max()
        .unwrap_or(0);
    let history_started = now - age - Duration::milliseconds(history_ms);
    for transfer in history {
        insert_measured_transfer(&case, transfer, history_started, phase).await;
    }
    let learned = case.instance_context(now).await;
    (case, learned)
}

#[tokio::test]
async fn m18_an_upload_estimate_learned_from_a_slow_shared_disk_matches_the_measured_time() {
    let runs = measure_uploads_on_one_slow_disk();
    let large_history: Vec<&MeasuredTransfer> = [
        &runs.history_alone,
        &runs.history_beside_seven,
        &runs.history_beside_eight,
    ]
    .into_iter()
    .flatten()
    .collect();
    let history: Vec<&MeasuredTransfer> = large_history
        .iter()
        .copied()
        .chain(&runs.history_small)
        .collect();
    let shared_sample = &runs.history_beside_eight[0];
    let worker_measured_beside_eight = WorkerContext {
        metrics: Some(WorkerMetricsView {
            upload_speed_mbps: Some(
                shared_sample.nar_bytes as f32 * 8.0 / 1000.0 / shared_sample.elapsed_ms as f32,
            ),
            ..WorkerMetricsView::default()
        }),
        ..WorkerContext::default()
    };

    let mut small_push_ms: Vec<i64> = runs.history_small.iter().map(|u| u.elapsed_ms).collect();
    small_push_ms.sort_unstable();
    let median_small_push_secs = small_push_ms[small_push_ms.len() / 2] as f64 / 1000.0;

    for age in [Duration::minutes(30), Duration::days(2)] {
        let (case, learned) = learned_from_history(&history, age, JobPhase::NarPush).await;
        assert!(
            learned
                .upload_cost
                .fixed_secs
                .is_some_and(|secs| (secs - median_small_push_secs).abs() < 1e-9),
            "{age}: the fixed part is the median small NarPush span: {learned:?}"
        );
        assert!(
            learned.upload_cost.fixed_secs.is_some()
                && learned.upload_cost.alone_secs_per_mb.is_some()
                && learned.upload_cost.shared_storage_mbps.is_some()
                && learned.uploads_sharing_storage.is_some(),
            "{age}: {learned:?}"
        );
        assert!(
            learned
                .compression_ratio
                .is_some_and(|ratio| (0.4..0.6).contains(&ratio)),
            "{age}: {learned:?}"
        );

        for (others, measured) in [
            (0, &runs.estimated_alone),
            (8, &runs.estimated_beside_eight),
        ] {
            let instance = InstanceContext {
                large_uploads_in_flight: others,
                ..learned.clone()
            };
            let estimate = upload_estimate(
                &instance,
                &WorkerContext::default(),
                ESTIMATED_NAR_BYTES as u64,
                true,
            );
            let actual = mean_secs(&measured.iter().collect::<Vec<_>>());
            assert_within_a_quarter(
                actual,
                estimate.upload_secs,
                &format!("{age}, {others} other uploads"),
            );
            assert_eq!(
                upload_estimate(
                    &instance,
                    &worker_measured_beside_eight,
                    ESTIMATED_NAR_BYTES as u64,
                    true,
                )
                .upload_secs,
                estimate.upload_secs,
                "a worker speed measured on shared storage changes nothing"
            );
        }

        let alone_cost_unlearned = InstanceContext {
            upload_cost: StorageTransferCost {
                alone_secs_per_mb: None,
                ..learned.upload_cost
            },
            ..learned
        };
        assert_within_a_quarter(
            mean_secs(&runs.estimated_alone.iter().collect::<Vec<_>>()),
            upload_estimate(
                &alone_cost_unlearned,
                &worker_measured_beside_eight,
                ESTIMATED_NAR_BYTES as u64,
                true,
            )
            .upload_secs,
            &format!("{age}, alone cost unlearned, worker speed measured beside eight"),
        );
        case.finish().await;
    }

    let too_few: Vec<&MeasuredTransfer> = runs.history_alone[..4]
        .iter()
        .chain(&runs.history_small)
        .collect();
    let (case, learned) =
        learned_from_history(&too_few, Duration::minutes(30), JobPhase::NarPush).await;
    assert!(learned.upload_cost.fixed_secs.is_some(), "{learned:?}");
    assert_eq!(learned.upload_cost.alone_secs_per_mb, None);
    assert_eq!(learned.upload_cost.shared_storage_mbps, None);
    assert_eq!(learned.uploads_sharing_storage, None);
    let fallbacks = upload_estimate(
        &learned,
        &WorkerContext::default(),
        ESTIMATED_NAR_BYTES as u64,
        true,
    )
    .fallbacks;
    for fallback in [Fallback::UploadCost, Fallback::StorageWriteSpeed] {
        assert!(fallbacks.contains(&fallback), "{fallbacks:?}");
    }
    case.finish().await;
}

async fn store_nars(store: &NarStore, seeds: std::ops::Range<u64>, nar_bytes: usize) {
    for seed in seeds {
        store_zstd_nar(
            store,
            &format!("{seed:032}"),
            &half_compressible_bytes(nar_bytes, seed),
        )
        .await;
    }
}

async fn download_together(
    store: &NarStore,
    origin: tokio::time::Instant,
    seeds: std::ops::Range<u64>,
    nar_bytes: usize,
) -> Vec<MeasuredTransfer> {
    store_nars(store, seeds.clone(), nar_bytes).await;
    let hashes: Vec<String> = seeds.map(|seed| format!("{seed:032}")).collect();
    let started_ms = whole_millis(origin.elapsed());
    let timings =
        futures::future::join_all(hashes.iter().map(|hash| time_worker_download(store, hash)))
            .await;
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    timings
        .into_iter()
        .map(|(elapsed, stored_bytes)| MeasuredTransfer {
            started_ms,
            elapsed_ms: whole_millis(elapsed),
            nar_bytes: nar_bytes as i64,
            stored_bytes: stored_bytes as i64,
            paths: 1,
        })
        .collect()
}

async fn download_one_after_another(
    store: &NarStore,
    origin: tokio::time::Instant,
    seeds: std::ops::Range<u64>,
    nar_bytes: usize,
) -> Vec<MeasuredTransfer> {
    let mut downloads = Vec::new();
    for seed in seeds {
        downloads.extend(download_together(store, origin, seed..seed + 1, nar_bytes).await);
    }
    downloads
}

const FETCH_ROUND_PARALLEL_READS: usize = 8;
const FETCH_ROUND_PATHS: u32 = 200;
const FETCH_ROUND_PATH_NAR_BYTES: usize = 100_000;

async fn fetch_rounds_one_after_another(
    store: &NarStore,
    origin: tokio::time::Instant,
    rounds: std::ops::Range<u64>,
) -> Vec<MeasuredTransfer> {
    let mut measured = Vec::new();
    for round in rounds {
        let seeds =
            round * u64::from(FETCH_ROUND_PATHS)..(round + 1) * u64::from(FETCH_ROUND_PATHS);
        store_nars(store, seeds.clone(), FETCH_ROUND_PATH_NAR_BYTES).await;
        let hashes: Vec<String> = seeds.map(|seed| format!("{seed:032}")).collect();
        let started_ms = whole_millis(origin.elapsed());
        let started = tokio::time::Instant::now();
        let stored_bytes: u64 = futures::stream::iter(&hashes)
            .map(|hash| time_worker_download(store, hash))
            .buffer_unordered(FETCH_ROUND_PARALLEL_READS)
            .map(|(_, stored_bytes)| stored_bytes)
            .fold(0, |sum, stored_bytes| async move { sum + stored_bytes })
            .await;
        let elapsed_ms = whole_millis(started.elapsed());
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        measured.push(MeasuredTransfer {
            started_ms,
            elapsed_ms,
            nar_bytes: i64::from(FETCH_ROUND_PATHS) * FETCH_ROUND_PATH_NAR_BYTES as i64,
            stored_bytes: stored_bytes as i64,
            paths: FETCH_ROUND_PATHS,
        });
    }
    measured
}

struct MeasuredFetchRounds {
    history_small: Vec<MeasuredTransfer>,
    history_rounds: Vec<MeasuredTransfer>,
    estimated_one_path: Vec<MeasuredTransfer>,
    estimated_round: Vec<MeasuredTransfer>,
}

fn measure_fetch_rounds_on_one_slow_disk() -> MeasuredFetchRounds {
    std::thread::spawn(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("a paused runtime")
            .block_on(async {
                let store = NarStore::over(std::sync::Arc::new(DiskSpeedLimitedStore::new(
                    1_000_000.0,
                    std::time::Duration::from_secs(1),
                )));
                let origin = tokio::time::Instant::now();
                MeasuredFetchRounds {
                    history_small: download_one_after_another(
                        &store,
                        origin,
                        300..325,
                        SMALL_NAR_BYTES,
                    )
                    .await,
                    history_rounds: fetch_rounds_one_after_another(&store, origin, 10..16).await,
                    estimated_one_path: download_one_after_another(
                        &store,
                        origin,
                        400..401,
                        ESTIMATED_NAR_BYTES,
                    )
                    .await,
                    estimated_round: fetch_rounds_one_after_another(&store, origin, 20..21).await,
                }
            })
    })
    .join()
    .expect("the fetch round measurement thread")
}

fn measure_downloads_on_one_slow_disk() -> MeasuredTransferRuns {
    std::thread::spawn(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("a paused runtime")
            .block_on(async {
                let store = NarStore::over(std::sync::Arc::new(DiskSpeedLimitedStore::new(
                    1_000_000.0,
                    std::time::Duration::from_secs(1),
                )));
                let origin = tokio::time::Instant::now();
                let mut history_alone =
                    download_one_after_another(&store, origin, 1..4, HISTORY_SMALLER_NAR_BYTES)
                        .await;
                history_alone.extend(
                    download_one_after_another(&store, origin, 10..13, HISTORY_LARGER_NAR_BYTES)
                        .await,
                );
                MeasuredTransferRuns {
                    history_alone,
                    history_beside_seven: download_together(
                        &store,
                        origin,
                        100..108,
                        HISTORY_SMALLER_NAR_BYTES,
                    )
                    .await,
                    history_beside_eight: download_together(
                        &store,
                        origin,
                        200..209,
                        HISTORY_LARGER_NAR_BYTES,
                    )
                    .await,
                    history_small: download_one_after_another(
                        &store,
                        origin,
                        300..325,
                        SMALL_NAR_BYTES,
                    )
                    .await,
                    estimated_alone: download_one_after_another(
                        &store,
                        origin,
                        400..402,
                        ESTIMATED_NAR_BYTES,
                    )
                    .await,
                    estimated_beside_eight: download_together(
                        &store,
                        origin,
                        500..509,
                        ESTIMATED_NAR_BYTES,
                    )
                    .await,
                }
            })
    })
    .join()
    .expect("the download measurement thread")
}

fn download_estimate(
    instance: &InstanceContext,
    worker: &WorkerContext<'_>,
    nar_bytes: u64,
    paths: u32,
) -> TimeEstimate {
    let estimate = BuildEstimate::default();
    let job = ScoredJob::new_build(
        "j",
        gradient_types::ids::ProjectId::now_v7(),
        ScoredBuild {
            architecture: "x86_64-linux",
            estimate: &estimate,
            ..Default::default()
        },
    );
    let context = JobContext {
        job: &job,
        missing_count: paths,
        missing_nar_size: nar_bytes,
        ..Default::default()
    };
    CandidateEstimate::new(&context, worker, instance).time
}

#[tokio::test]
async fn m19_a_download_estimate_learned_from_a_slow_shared_disk_matches_the_measured_time() {
    let runs = measure_downloads_on_one_slow_disk();
    let history: Vec<&MeasuredTransfer> = [
        &runs.history_alone,
        &runs.history_beside_seven,
        &runs.history_beside_eight,
        &runs.history_small,
    ]
    .into_iter()
    .flatten()
    .collect();
    let estimated = &runs.estimated_alone[0];
    let stored_per_nar_byte = estimated.stored_bytes as f64 / estimated.nar_bytes as f64;
    let shared_sample = &runs.history_beside_eight[0];
    let worker_measured_beside_eight = WorkerContext {
        metrics: Some(WorkerMetricsView {
            download_speed_mbps: Some(
                shared_sample.nar_bytes as f32 * 8.0 / 1000.0 / shared_sample.elapsed_ms as f32,
            ),
            ..WorkerMetricsView::default()
        }),
        ..WorkerContext::default()
    };

    for age in [Duration::minutes(30), Duration::days(2)] {
        let (case, learned) = learned_from_history(&history, age, JobPhase::NarFetch).await;
        let cost = learned.download_cost;
        assert!(
            cost.fixed_secs.is_some()
                && cost.alone_secs_per_mb.is_some()
                && cost.shared_storage_mbps.is_some(),
            "{age}: {learned:?}"
        );
        for (others, measured) in [
            (0, &runs.estimated_alone),
            (8, &runs.estimated_beside_eight),
        ] {
            let instance = InstanceContext {
                large_downloads_in_flight: others,
                compression_ratio: Some(stored_per_nar_byte),
                ..learned.clone()
            };
            let estimate = download_estimate(
                &instance,
                &WorkerContext::default(),
                ESTIMATED_NAR_BYTES as u64,
                1,
            );
            assert_within_a_quarter(
                mean_secs(&measured.iter().collect::<Vec<_>>()),
                estimate.download_secs,
                &format!("{age}, {others} other downloads"),
            );
            assert_eq!(
                download_estimate(
                    &instance,
                    &worker_measured_beside_eight,
                    ESTIMATED_NAR_BYTES as u64,
                    1,
                )
                .download_secs,
                estimate.download_secs,
                "a worker speed measured on shared storage changes nothing"
            );
        }
        case.finish().await;
    }

    let (case, unlearned) =
        learned_from_history(&[], Duration::minutes(30), JobPhase::NarFetch).await;
    let fallbacks = download_estimate(
        &unlearned,
        &WorkerContext::default(),
        ESTIMATED_NAR_BYTES as u64,
        1,
    )
    .fallbacks;
    for fallback in [
        Fallback::DownloadCost,
        Fallback::StorageReadSpeed,
        Fallback::DownloadSpeed,
    ] {
        assert!(fallbacks.contains(&fallback), "{fallbacks:?}");
    }
    case.finish().await;
}

#[tokio::test]
#[ignore = "known gap, fails: the per-path read time of parallel fetch rounds is folded into the per-MB download cost"]
async fn m20_a_download_estimate_learned_from_fetch_rounds_of_many_paths_is_compared_with_the_measured_time()
 {
    let rounds = measure_fetch_rounds_on_one_slow_disk();
    let history: Vec<&MeasuredTransfer> = rounds
        .history_small
        .iter()
        .chain(&rounds.history_rounds)
        .collect();
    let (case, learned) =
        learned_from_history(&history, Duration::minutes(30), JobPhase::NarFetch).await;
    let one_path = &rounds.estimated_one_path[0];
    let instance = InstanceContext {
        compression_ratio: Some(one_path.stored_bytes as f64 / one_path.nar_bytes as f64),
        ..learned
    };
    for (measured, what) in [
        (one_path, "one large path"),
        (&rounds.estimated_round[0], "a fetch round like the history"),
    ] {
        let estimate = download_estimate(
            &instance,
            &WorkerContext::default(),
            measured.nar_bytes as u64,
            measured.paths,
        );
        assert_within_a_quarter(
            measured.elapsed_ms as f64 / 1000.0,
            estimate.download_secs + estimate.path_secs,
            what,
        );
    }
    case.finish().await;
}

#[tokio::test]
async fn m08_only_a_real_build_or_an_oom_kill_writes_a_metric_row() {
    let case = SchedulerCase::start(shape().two(EvaluationId::now_v7())).await;
    case.connect(W1, w_all().slots(2).ram_total_mb(8_000)).await;
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    let mut assignments: HashMap<String, DispatchedJobId> = HashMap::new();
    for _ in 0..2 {
        let taken = case
            .request_job(W1, JobKind::Build)
            .await
            .expect("step 1: W1 takes a build");
        assignments.insert(taken.job_id().to_owned(), taken.assignment_id());
    }
    for key in [&a, &b] {
        case.report_building(W1, key).await;
    }
    case.check("step 1").await;

    case.fail(
        W1,
        &a,
        assignments[&a],
        failure(BuildFailureKind::Permanent)
            .error("exit 1")
            .spans(vec![span(JobPhase::Build, 0, 1)])
            .elapsed_ms(1),
    )
    .await;
    assert_eq!(
        case.derivation_metrics(A).await,
        vec![],
        "after 2: derivation_metric(A)"
    );
    case.check("step 2").await;

    case.fail(
        W1,
        &b,
        assignments[&b],
        failure(BuildFailureKind::Transient)
            .error("oom")
            .spans(vec![span(JobPhase::Build, 0, 1)])
            .elapsed_ms(1)
            .metrics(BuildMetrics {
                oom_killed: true,
                peak_ram_mb: Some(4000),
                ..Default::default()
            }),
    )
    .await;
    let metrics: Vec<_> = case
        .derivation_metrics(B)
        .await
        .into_iter()
        .map(|m| {
            (
                m.oom_killed,
                m.peak_ram_mb,
                m.output_count,
                m.output_hashes,
                m.dispatched_job,
            )
        })
        .collect();
    assert_eq!(
        metrics,
        vec![(
            true,
            Some(4000),
            1,
            vec![B_OUT.to_owned()],
            Some(assignments[&b])
        )],
        "after 3: derivation_metric(B)"
    );
    let first = case
        .attempts(B)
        .await
        .into_iter()
        .next()
        .map(|t| (t.outcome, t.reason));
    assert_eq!(
        first,
        Some((AttemptOutcome::Failed, Some(AttemptFailureReason::Oom))),
        "after 3: att(B)[0]"
    );
    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::FailedTransient,
        "after 3: sb(B).status"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn m13_derivation_metric_rows_carry_the_build_project_and_its_worker_registration_not_the_workers_other_project()
 {
    let project_x_evaluation_id = EvaluationId::now_v7();
    let second_project_evaluation_id_without_dispatched_job = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evalq(second_project_evaluation_id_without_dispatched_job)
            .worker_registration(W1)
            .two(project_x_evaluation_id)
            .worker_registration(W1),
    )
    .await;
    let built_project_id = case.db.project_of(project_x_evaluation_id).await;
    let worker_1_worker_registration_id_in_project_x = case
        .db
        .rows::<worker_registration::Entity>()
        .await
        .into_iter()
        .find(|row| row.worker_id == W1 && row.peer_id == built_project_id)
        .expect("W1 is on the registration list for project X.")
        .id;
    case.connect(W1, w_all().slots(2)).await;
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    let mut assignments: HashMap<String, DispatchedJobId> = HashMap::new();
    for _ in 0..2 {
        let taken = case
            .request_job(W1, JobKind::Build)
            .await
            .expect("step 1: W1 takes a build");
        assignments.insert(taken.job_id().to_owned(), taken.assignment_id());
    }
    for key in [&a, &b] {
        case.report_building(W1, key).await;
    }
    case.check("step 1").await;

    case.report_build_output(
        W1,
        &a,
        vec![build_output(A, A_OUT)],
        false,
        Some(BuildMetrics {
            peak_ram_mb: Some(100),
            ..Default::default()
        }),
    )
    .await;
    case.fail(
        W1,
        &b,
        assignments[&b],
        failure(BuildFailureKind::Transient)
            .error("oom")
            .spans(vec![span(JobPhase::Build, 0, 1)])
            .elapsed_ms(1)
            .metrics(BuildMetrics {
                oom_killed: true,
                peak_ram_mb: Some(4000),
                ..Default::default()
            }),
    )
    .await;
    let mut worker_registration_team_worker_project_rows_from_all_derivation_metrics_of_both_builds =
        case.derivation_metrics(A).await;
    worker_registration_team_worker_project_rows_from_all_derivation_metrics_of_both_builds
        .extend(case.derivation_metrics(B).await);
    assert_eq!(
        worker_registration_team_worker_project_rows_from_all_derivation_metrics_of_both_builds
            .into_iter()
            .map(|m| (m.worker_registration, m.team_worker, m.project))
            .collect::<Vec<_>>(),
        vec![
            (
                Some(worker_1_worker_registration_id_in_project_x),
                None,
                Some(built_project_id),
            );
            2
        ],
        "After 2: credentials and project of derivation_metric(A) and derivation_metric(B)"
    );

    case.finish().await;
}

const TEST_WORKER_ADVERTISED_TOTAL_RAM_MB: u64 = 16_000;
const TEST_WORKER_CPU_CORE_COUNT: u32 = 8;

type PeakRamAndBuildCorePairs = Vec<(Option<i64>, Option<i32>)>;

async fn run_scheduler_case_build_a_then_oom_b_and_return_peak_ram_and_cores_pairs(
    success_build_metrics: BuildMetrics,
    out_of_memory_failure_build_metrics: BuildMetrics,
) -> (PeakRamAndBuildCorePairs, PeakRamAndBuildCorePairs) {
    let case = SchedulerCase::start(shape().two(EvaluationId::now_v7())).await;
    case.connect(
        W1,
        w_all()
            .slots(2)
            .cpus(TEST_WORKER_CPU_CORE_COUNT)
            .ram_total_mb(TEST_WORKER_ADVERTISED_TOTAL_RAM_MB),
    )
    .await;
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    let mut dispatched_job_id_by_job_id: HashMap<String, DispatchedJobId> = HashMap::new();
    for _ in 0..2 {
        let taken = case
            .request_job(W1, JobKind::Build)
            .await
            .expect("W1 can obtain a build.");
        dispatched_job_id_by_job_id.insert(taken.job_id().to_owned(), taken.assignment_id());
    }
    for key in [&a, &b] {
        case.report_building(W1, key).await;
    }

    case.report_build_output(
        W1,
        &a,
        vec![build_output(A, A_OUT)],
        false,
        Some(success_build_metrics),
    )
    .await;
    case.fail(
        W1,
        &b,
        dispatched_job_id_by_job_id[&b],
        failure(BuildFailureKind::Transient)
            .error("oom")
            .spans(vec![span(JobPhase::Build, 0, 1)])
            .elapsed_ms(1)
            .metrics(BuildMetrics {
                oom_killed: true,
                ..out_of_memory_failure_build_metrics
            }),
    )
    .await;
    let derivation_metric_row_to_peak_ram_and_build_cores =
        |rows: Vec<gradient_entity::derivation_metric::Model>| {
            rows.into_iter()
                .map(|m| (m.peak_ram_mb, m.build_cores))
                .collect::<Vec<_>>()
        };
    let pairs_of_a_and_b = (
        derivation_metric_row_to_peak_ram_and_build_cores(case.derivation_metrics(A).await),
        derivation_metric_row_to_peak_ram_and_build_cores(case.derivation_metrics(B).await),
    );
    case.finish().await;
    pairs_of_a_and_b
}

#[tokio::test]
async fn m14_derivation_metric_row_holds_advertised_ram_and_cores_for_successful_build_and_keeps_out_of_memory_sample_unchanged()
 {
    let (a, b) = run_scheduler_case_build_a_then_oom_b_and_return_peak_ram_and_cores_pairs(
        BuildMetrics {
            peak_ram_mb: Some(TEST_WORKER_ADVERTISED_TOTAL_RAM_MB * 1_000),
            build_cores: Some(TEST_WORKER_CPU_CORE_COUNT * 64),
            ..Default::default()
        },
        BuildMetrics {
            peak_ram_mb: Some(4_000),
            build_cores: Some(4),
            ..Default::default()
        },
    )
    .await;

    assert_eq!(
        a,
        vec![(
            Some(TEST_WORKER_ADVERTISED_TOTAL_RAM_MB as i64),
            Some(TEST_WORKER_CPU_CORE_COUNT as i32)
        )],
        "The nominal RAM and core count of W1 fill the metric row for A instead of the reported values."
    );
    assert_eq!(
        b,
        vec![(Some(4_000), Some(4))],
        "Tests store the honest out-of-memory sample for B unchanged."
    );
}

#[tokio::test]
async fn m15_out_of_memory_build_metric_row_limits_overreported_worker_peak_ram_and_build_core_count_to_advertised_total_and_keeps_honest_success_sample()
 {
    let (a, b) = run_scheduler_case_build_a_then_oom_b_and_return_peak_ram_and_cores_pairs(
        BuildMetrics {
            peak_ram_mb: Some(2_000),
            build_cores: Some(2),
            ..Default::default()
        },
        BuildMetrics {
            peak_ram_mb: Some(TEST_WORKER_ADVERTISED_TOTAL_RAM_MB * 1_000),
            build_cores: Some(TEST_WORKER_CPU_CORE_COUNT * 64),
            ..Default::default()
        },
    )
    .await;

    assert_eq!(
        b,
        vec![(
            Some(TEST_WORKER_ADVERTISED_TOTAL_RAM_MB as i64),
            Some(TEST_WORKER_CPU_CORE_COUNT as i32)
        )],
        "The out-of-memory metric rows for B store the nominal RAM and core count of W1, not the reported values."
    );
    assert_eq!(
        a,
        vec![(Some(2_000), Some(2))],
        "Honest samples of A keep their original form in storage."
    );
}

#[tokio::test]
async fn m09_build_assigned_to_first_requesting_worker_without_score_report() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    case.check("step 1").await;

    let taken = case.request_job(W1, JobKind::Build).await;
    assert_eq!(
        taken.as_ref().map(|j| j.job_id().to_owned()),
        Some(a.clone()),
        "after 2: result.job_id"
    );
    let row = case
        .open_assignment(&a)
        .await
        .expect("after 2: open(build:A)");
    assert_eq!(
        breakdown(&row.score_breakdown).vetoes,
        Vec::<String>::new(),
        "after 2: open(build:A).score_breakdown.vetoes"
    );
    assert_eq!(
        row.missing_nar_size,
        Some(0),
        "after 2: open(build:A).missing_nar_size"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn m10_equal_scores_tie_to_the_smaller_job_id_and_the_row_keeps_the_score() {
    let seed = shape()
        .two(EvaluationId::now_v7())
        .add_missing_cached_build_input(A, D, D_OUT)
        .add_missing_cached_build_input(B, N, N_OUT);
    let case = SchedulerCase::start(seed).await;
    case.connect(W1, w_all()).await;
    let (a, b) = (case.key(A).await, case.key(B).await);
    let smaller = a.clone().min(b.clone());

    case.admit_startable_moves().await;
    case.check("step 1").await;

    let taken = case.request_job(W1, JobKind::Build).await;
    assert_eq!(
        taken.as_ref().map(|j| j.job_id().to_owned()),
        Some(smaller.clone()),
        "after 2: result.job_id"
    );
    let row = case
        .open_assignment(&smaller)
        .await
        .expect("after 2: open(smaller key)");
    assert_eq!(
        (
            row.missing_count,
            row.missing_nar_size,
            row.dependency_count
        ),
        (Some(1), Some(5), Some(1)),
        "after 2: missing_count, missing_nar_size, dependency_count"
    );
    let ready_at = row.ready_at.expect("after 2: ready_at set");
    assert!(is_recent(ready_at), "after 2: ready_at ~t_ready");
    assert!(row.queued_at <= ready_at, "after 2: queued_at <= ready_at");
    let total = breakdown(&row.score_breakdown).total;
    assert!(
        (row.score - total).abs() < 1e-9,
        "after 2: score {} == score_breakdown.total {total}",
        row.score
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn m11_outputs_present_on_the_worker_lift_the_predicted_resource_penalty() {
    let mut seed = shape().one(EvaluationId::now_v7(), A, A_OUT);
    for i in 1..=20 {
        seed = seed.derivation_metric(move |m| {
            m.peak_ram_mb = Some(60_000);
            m.build_time_ms = Some(60_000);
            m.created_at = ago(60 * i);
        });
    }
    let case = SchedulerCase::start(seed).await;
    case.connect(W1, w_all().ram_total_mb(16_000)).await;
    case.connect(W2, w_all().ram_total_mb(8000)).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    case.install_worker_local_store_bloom_filter(W1, &[A_OUT])
        .await;
    case.check("step 1").await;

    let refused = case.request_job(W2, JobKind::Build).await;
    assert!(refused.is_none(), "after 2: result == nothing");
    case.check("step 2").await;

    let taken = case.request_job(W1, JobKind::Build).await;
    assert_eq!(
        taken.as_ref().map(|j| j.job_id().to_owned()),
        Some(a.clone()),
        "after 3: result.job_id"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn m13_completed_build_updates_only_the_completing_workers_store_summary() {
    let seed = shape()
        .chain(EvaluationId::now_v7())
        .add_missing_cached_build_input(B, D, D_OUT)
        .derivation(C)
        .inputs_recorded()
        .probed()
        .drv_cached()
        .entry_point(&attr_of(C))
        .job()
        .output(C_OUT)
        .depends_on(B);
    let case = SchedulerCase::start_with(seed, |c| c.build.retry_backoff_secs = 1).await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    case.install_worker_local_store_bloom_filter(W1, &[]).await;
    case.install_worker_local_store_bloom_filter(W2, &[]).await;
    let (a, b, c) = (case.key(A).await, case.key(B).await, case.key(C).await);

    case.admit_startable_moves().await;
    let b1 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:B")
        .assignment_id();
    assert_eq!(
        read_open_assignment_missing_count_and_nar_size_for_job_key(&case, &b).await,
        (Some(1), Some(5)),
        "after 1: open(build:B) misses D on W1"
    );
    case.check("step 1").await;

    case.report_building(W1, &b).await;
    case.commit_nar(output_nar(B, B_OUT)).await;
    case.complete(W1, &b, b1, vec![span(JobPhase::Build, 0, 1000)], 1000)
        .await;
    case.admit_startable_moves().await;
    case.check("step 2").await;

    let assignment = case
        .request_job(W2, JobKind::Build)
        .await
        .expect("after 3: W2 gets a dependent of B");
    let first_dependent_job_key_received_by_worker_w2 = assignment.job_id().to_owned();
    let remaining_dependent_build_job_key_for_worker_w1 =
        if first_dependent_job_key_received_by_worker_w2 == a {
            c.clone()
        } else {
            a.clone()
        };
    assert!(
        [&a, &c].contains(&&first_dependent_job_key_received_by_worker_w2),
        "after 3: W2 gets build:A or build:C"
    );
    assert_eq!(
        read_open_assignment_missing_count_and_nar_size_for_job_key(
            &case,
            &first_dependent_job_key_received_by_worker_w2
        )
        .await,
        (Some(1), Some(5)),
        "after 3: W2 still misses B's output"
    );
    case.check("step 3").await;

    case.report_building(W2, &first_dependent_job_key_received_by_worker_w2)
        .await;
    case.fail(
        W2,
        &first_dependent_job_key_received_by_worker_w2,
        assignment.assignment_id(),
        failure(BuildFailureKind::Transient).elapsed_ms(1),
    )
    .await;
    case.check("step 4").await;

    let taken = case.request_job(W1, JobKind::Build).await;
    assert_eq!(
        taken.as_ref().map(|j| j.job_id().to_owned()),
        Some(remaining_dependent_build_job_key_for_worker_w1.clone()),
        "after 5: W1 gets the other dependent of B"
    );
    assert_eq!(
        read_open_assignment_missing_count_and_nar_size_for_job_key(
            &case,
            &remaining_dependent_build_job_key_for_worker_w1
        )
        .await,
        (Some(0), Some(0)),
        "after 5: W1 holds B's output without a new store summary"
    );
    case.check("step 5").await;

    case.disconnect(W1).await;
    tokio::time::sleep(std::time::Duration::from_secs_f64(1.2)).await;
    case.requeue_transient_retries().await;
    case.admit_startable_moves().await;
    let taken = case.request_job(W2, JobKind::Build).await;
    assert_eq!(
        taken.as_ref().map(|j| j.job_id().to_owned()),
        Some(first_dependent_job_key_received_by_worker_w2.clone()),
        "after 6: W2 gets the failed dependent again once no other worker is left"
    );
    assert_eq!(
        read_open_assignment_missing_count_and_nar_size_for_job_key(
            &case,
            &first_dependent_job_key_received_by_worker_w2
        )
        .await,
        (Some(1), Some(5)),
        "after 6: the failed build added nothing to W2's store summary"
    );
    case.check("step 6").await;

    case.finish().await;
}

#[tokio::test]
async fn m16_ram_above_only_worker_capacity_is_taken_by_that_worker() {
    let mut seed = shape().one(EvaluationId::now_v7(), A, A_OUT);
    for i in 1..=20 {
        seed = seed.derivation_metric(move |m| {
            m.peak_ram_mb = Some(60_000);
            m.build_time_ms = Some(60_000);
            m.created_at = ago(60 * i);
        });
    }
    let case = SchedulerCase::start(seed).await;
    case.connect(W1, w_all().ram_total_mb(8000)).await;
    let a = case.key(A).await;
    case.admit_startable_moves().await;
    case.sample_workers().await;

    case.run_orphaned_dispatch_pass().await;
    case.run_closed_worker_job_pass().await;
    case.eval_completion_watchdog().await;

    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 1: sb(A).status"
    );
    assert!(case.attempts(A).await.is_empty(), "after 1: attempts(A)");
    assert!(case.pending(&a).await, "after 1: pending(A)");
    case.check("step 1").await;

    let taken = case.request_job(W1, JobKind::Build).await;
    assert_eq!(
        taken.as_ref().map(|j| j.job_id().to_owned()),
        Some(a.clone()),
        "After 1: W1 acquired A"
    );
    case.check("step 2").await;

    case.finish().await;
}

async fn read_open_assignment_missing_count_and_nar_size_for_job_key(
    case: &SchedulerCase,
    key: &str,
) -> (Option<i32>, Option<i64>) {
    let row = case
        .open_assignment(key)
        .await
        .unwrap_or_else(|| panic!("open({key})"));
    (row.missing_count, row.missing_nar_size)
}

fn whole_second_now() -> NaiveDateTime {
    gradient_types::now()
        .with_nanosecond(0)
        .expect("a whole second")
}

fn windowed(w5m: f64, w1h: f64, w24h: f64) -> Windowed {
    Windowed {
        w5m: Some(w5m),
        w1h: Some(w1h),
        w24h: Some(w24h),
    }
}

#[tokio::test]
async fn m21_a_ready_build_goes_to_the_idle_worker_that_scores_it_higher_not_the_first_to_ask() {
    let seed = shape()
        .one(EvaluationId::now_v7(), A, A_OUT)
        .add_missing_cached_build_input(A, D, D_OUT);
    let case = SchedulerCase::start(seed).await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    case.install_worker_local_store_bloom_filter(W1, &[]).await;
    case.install_worker_local_store_bloom_filter(W2, &[D_OUT])
        .await;
    case.job_limit(W2, JobKind::Build, 1).await;
    case.job_limit(W1, JobKind::Build, 1).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    let first = case.claim_waiting_assignments(W1).await;
    assert!(first.is_empty(), "after 1: W1 leaves build:A to W2");
    case.check("step 1").await;

    let taken = case.claim_waiting_assignments(W2).await;
    assert_eq!(
        taken.first().map(|j| j.job_id().to_owned()),
        Some(a),
        "after 2: W2 takes build:A"
    );
    case.check("step 2").await;

    case.finish().await;
}

fn breakdown(stored: &serde_json::Value) -> ScoreBreakdown {
    serde_json::from_value(stored.clone()).expect("a score breakdown")
}

#[tokio::test]
async fn a_build_admitted_between_ticks_scores_with_rank_zero_until_the_tick_recomputes() {
    let e = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evaluation(e)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .entry_point(&attr_of(A))
            .job()
            .output(A_OUT)
            .depends_on(B)
            .derivation(B)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .job()
            .output(B_OUT)
            .depends_on(C)
            .derivation(C)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .job()
            .output(C_OUT)
            .build_status(BuildStatus::Queued),
    )
    .await;
    let build_key = case.key(C).await;

    case.build_kick_pass().await;
    assert_eq!(case.critical_path_recomputes(), 0);
    assert_eq!(case.pending_rank(&build_key).await, 0.0);
    assert_eq!(case.waiting_state_refreshes(), 0);

    case.build_timer_pass(true).await;
    assert_eq!(case.critical_path_recomputes(), 1);
    assert!(case.pending_rank(&build_key).await > 0.0);
    assert_eq!(case.waiting_state_refreshes(), 1);
    case.finish().await;
}

#[tokio::test]
async fn kick_and_timer_passes_run_while_a_refresh_is_in_flight() {
    let e = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evaluation(e)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .entry_point(&attr_of(A))
            .job()
            .output(A_OUT)
            .depends_on(B)
            .derivation(B)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .job()
            .output(B_OUT)
            .build_status(BuildStatus::Queued),
    )
    .await;
    let build_key = case.key(B).await;
    let project = case.db.project_of(e).await;
    let graph_maintenance = case.scheduler.maintenance_state.lock().await;
    case.scheduler
        .admitted_evaluations
        .lock()
        .insert(e, project);
    crate::loops::spawn_critical_path_refresh(&case.scheduler, false);

    tokio::time::timeout(std::time::Duration::from_secs(20), case.build_kick_pass())
        .await
        .expect("the kick pass does not wait for the refresh");
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        crate::loops::build_timer_pass(&case.scheduler, false),
    )
    .await
    .expect("the timer pass does not wait for the refresh");

    assert!(case.pending_build_job(&build_key).await.is_some());
    assert_eq!(case.pending_rank(&build_key).await, 0.0);
    assert!(
        case.scheduler
            .critical_path_recompute_state
            .lock()
            .critical_path_task
            .as_ref()
            .is_some_and(|task| !task.is_finished())
    );
    drop(graph_maintenance);
    case.await_refresh_and_rerank().await;
    case.build_timer_pass(false).await;
    assert!(case.pending_rank(&build_key).await > 0.0);
    case.finish().await;
}

#[tokio::test]
async fn a_resync_requested_during_a_running_refresh_runs_after_it() {
    let e = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().chain(e)).await;
    case.build_timer_pass(false).await;
    let project = case.db.project_of(e).await;
    let graph_maintenance = case.scheduler.maintenance_state.lock().await;
    case.scheduler
        .admitted_evaluations
        .lock()
        .insert(e, project);
    crate::loops::spawn_critical_path_refresh(&case.scheduler, false);
    crate::loops::spawn_critical_path_refresh(&case.scheduler, true);
    drop(graph_maintenance);
    case.await_refresh_and_rerank().await;
    assert!(case.scheduler.admitted_evaluations.lock().is_empty());
    let recomputes = case.critical_path_recomputes();

    crate::loops::spawn_critical_path_refresh(&case.scheduler, false);
    case.await_refresh_and_rerank().await;

    assert_eq!(case.critical_path_recomputes(), recomputes + 1);
    case.finish().await;
}

#[tokio::test]
async fn an_evaluation_missing_from_the_graph_is_retried_without_estimates() {
    let e = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().chain(e)).await;
    let project = gradient_entity::ids::ProjectId::now_v7();
    let estimate_calls = std::sync::atomic::AtomicUsize::new(0);

    let evaluations_to_retry = crate::build_time_longest_chain::refresh_critical_paths(
        &case.db.connection(),
        &gradient_db::scheduling::dependency_graph::DependencyGraph::default(),
        &crate::build_time_longest_chain::EvaluationCriticalPathCache::default(),
        &HashMap::from([(e, project)]),
        crate::build_time_longest_chain::CriticalPathRecomputeRule::RecomputeAll,
        |derivations, _| {
            estimate_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            async move { Ok(derivations.into_iter().map(|d| (d, 1.0)).collect()) }
        },
    )
    .await
    .expect("the critical paths refresh");

    assert_eq!(evaluations_to_retry, HashMap::from([(e, project)]));
    assert_eq!(estimate_calls.load(std::sync::atomic::Ordering::Relaxed), 0);
    case.finish().await;
}

#[tokio::test]
async fn partially_walked_evaluation_is_recomputed_when_builds_arrive() {
    let e = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().chain(e)).await;
    let ready = case.sb(B).await;
    assert_eq!(critical_path_seconds_of(&case, &ready).await, 2.0);
    assert_eq!(
        critical_path_seconds_of(&case, &ready).await,
        2.0,
        "an unchanged evaluation keeps its value"
    );

    add_build_depending_on(&case, e, C, A).await;

    assert_eq!(critical_path_seconds_of(&case, &ready).await, 3.0);
    case.finish().await;
}

#[tokio::test]
async fn a_refresh_after_growth_estimates_only_new_derivations() {
    let e = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().chain(e)).await;
    let cache = crate::build_time_longest_chain::EvaluationCriticalPathCache::default();
    let (a, b) = (case.db.id_of(A).await, case.db.id_of(B).await);
    assert_eq!(
        derivations_estimated_on_refresh(&case, &cache, e).await,
        HashSet::from([a, b])
    );

    add_build_depending_on(&case, e, C, A).await;

    assert_eq!(
        derivations_estimated_on_refresh(&case, &cache, e).await,
        HashSet::from([case.db.id_of(C).await])
    );
    case.finish().await;
}

#[tokio::test]
async fn a_pass_refresh_keeps_cached_evaluations_outside_the_pass() {
    use crate::build_time_longest_chain::{EvaluationCriticalPath, all_cached_evaluations};

    let e = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().chain(e)).await;
    let cache = crate::build_time_longest_chain::EvaluationCriticalPathCache::default();
    let finished = EvaluationId::now_v7();
    cache.lock().insert(
        finished,
        EvaluationCriticalPath::new(
            None,
            gradient_entity::ids::ProjectId::now_v7(),
            0,
            HashMap::new(),
            HashMap::new(),
        ),
    );

    derivations_estimated_on_refresh(&case, &cache, e).await;
    assert!(cache.lock().contains_key(&finished));
    assert!(cache.lock().contains_key(&e));

    let every_cached = all_cached_evaluations(&cache);
    crate::build_time_longest_chain::refresh_critical_paths(
        &case.db.connection(),
        &case.ctx.memory.derivation_dependencies,
        &cache,
        &every_cached,
        crate::build_time_longest_chain::CriticalPathRecomputeRule::RecomputeAll,
        |derivations, _| async move { Ok(derivations.into_iter().map(|d| (d, 1.0)).collect()) },
    )
    .await
    .expect("the critical paths refresh");
    assert!(!cache.lock().contains_key(&finished));
    assert!(cache.lock().contains_key(&e));
    case.finish().await;
}

async fn derivations_estimated_on_refresh(
    case: &SchedulerCase,
    cache: &crate::build_time_longest_chain::EvaluationCriticalPathCache,
    e: EvaluationId,
) -> HashSet<gradient_entity::ids::DerivationId> {
    let estimated = gradient_util::sync::Mutex::<HashSet<_>>::default();
    let graph = &case.ctx.memory.derivation_dependencies;
    gradient_db::scheduling::dependency_graph_load::load_in_flight_evaluations(
        &case.db.connection(),
        graph,
    )
    .await
    .expect("the running evaluation loads into memory");
    crate::build_time_longest_chain::refresh_critical_paths(
        &case.db.connection(),
        graph,
        cache,
        &HashMap::from([(e, gradient_entity::ids::ProjectId::now_v7())]),
        crate::build_time_longest_chain::CriticalPathRecomputeRule::NewOrIncreasedBuildCount,
        |derivations, _| {
            estimated.lock().extend(derivations.iter().copied());
            async move { Ok(derivations.into_iter().map(|d| (d, 1.0)).collect()) }
        },
    )
    .await
    .expect("the critical paths refresh");
    estimated.into_inner()
}

async fn critical_path_seconds_of(
    case: &SchedulerCase,
    ready: &gradient_entity::derivation_build::Model,
) -> f64 {
    let load = || crate::loops::pending_build_jobs(&case.scheduler, vec![ready.clone()]);
    load().await.expect("the ready build loads");
    case.build_timer_pass(false).await;
    let jobs = load().await.expect("the ready build loads");
    jobs[0].1.critical_path_seconds
}

#[tokio::test]
async fn s30_reported_outputs_are_in_the_workers_bloom_filter_before_completion() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    case.install_worker_local_store_bloom_filter(W1, &[]).await;
    let a = case.key(A).await;
    case.admit_startable_moves().await;
    case.request_job(W1, JobKind::Build)
        .await
        .expect("W1 takes the build");
    case.report_building(W1, &a).await;
    assert!(!case.worker_store_holds(W1, A_OUT).await);

    case.report_build_output(W1, &a, vec![build_output(A, A_OUT)], false, None)
        .await;

    assert!(case.worker_store_holds(W1, A_OUT).await);
    case.finish().await;
}

async fn add_build_depending_on(case: &SchedulerCase, e: EvaluationId, path: &str, input: &str) {
    use gradient_entity::ids::{BuildJobId, DerivationBuildId, DerivationId, EntryPointId};
    use gradient_entity::{
        build_job, derivation, derivation_build, derivation_dependency, entry_point, evaluation,
    };
    use sea_orm::EntityTrait;

    let db = case.db.connection();
    let task = evaluation::Entity::find_by_id(e)
        .one(&db)
        .await
        .expect("the evaluation loads")
        .and_then(|evaluation| evaluation.task)
        .expect("the evaluation has a task");
    let (hash, name) = path
        .trim_end_matches(".drv")
        .split_once('-')
        .expect("a store path name");
    let derivation = gradient_db::rows::insert::<derivation::Entity, _>(
        &db,
        derivation::Model {
            id: DerivationId::now_v7(),
            hash: hash.into(),
            name: name.into(),
            architecture: "x86_64-linux".into(),
            inputs_recorded: true,
            created_at: gradient_types::now(),
            ..Default::default()
        },
    )
    .await
    .expect("the arriving derivation inserts");
    let shared_build = gradient_db::rows::insert::<derivation_build::Entity, _>(
        &db,
        derivation_build::Model {
            id: DerivationBuildId::now_v7(),
            derivation: derivation.id,
            blocking_deps: 1,
            wanted: true,
            created_at: gradient_types::now(),
            updated_at: gradient_types::now(),
            ..Default::default()
        },
    )
    .await
    .expect("the arriving shared build inserts");
    gradient_db::rows::insert::<build_job::Entity, _>(
        &db,
        build_job::Model {
            id: BuildJobId::now_v7(),
            evaluation: e,
            derivation: derivation.id,
            derivation_build: shared_build.id,
            score_breakdown: serde_json::json!({}),
            created_at: gradient_types::now(),
            ..Default::default()
        },
    )
    .await
    .expect("the arriving build job inserts");
    gradient_db::rows::insert::<entry_point::Entity, _>(
        &db,
        entry_point::Model {
            id: EntryPointId::now_v7(),
            task,
            evaluation: e,
            derivation: derivation.id,
            eval: format!("pkg.{name}"),
            created_at: gradient_types::now(),
            ..Default::default()
        },
    )
    .await
    .expect("the arriving entry point inserts");
    gradient_db::rows::insert::<derivation_dependency::Entity, _>(
        &db,
        derivation_dependency::Model {
            derivation: derivation.id,
            dependency: case.db.id_of(input).await,
            ..Default::default()
        },
    )
    .await
    .expect("the arriving edge inserts");
    case.ctx.memory.derivation_dependencies.add_derivations(
        Some(e),
        &[
            gradient_db::scheduling::dependency_graph::EvaluationDerivation {
                id: derivation.id,
                hash: hash.into(),
                name: name.into(),
                drv_file_reported: true,
                build_dependency_ids: vec![case.db.id_of(input).await],
            },
        ],
    );
}

#[tokio::test]
async fn a_chain_priority_build_is_scored_whatever_the_window() {
    let e = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().chain(e)).await;
    case.build_timer_pass(false).await;
    let chain_key = case.key(B).await;
    let chain_build = case
        .pending_build_job(&chain_key)
        .await
        .expect("the chain build is pending");
    assert!(chain_build.chain.priority > 0.0);

    let older_builds: Vec<_> = (0..400_i64)
        .map(|index| {
            let shared_build = gradient_entity::ids::DerivationBuildId::now_v7();
            let mut build = crate::test_jobs::build_job(e, chain_build.project_id, shared_build);
            build.ready_at = chain_build.ready_at - Duration::milliseconds(401 - index);
            build.queued_at = build.ready_at;
            (
                crate::cluster::Route::Single,
                crate::jobs::build_job_key(shared_build),
                crate::jobs::PendingJob::Build(build),
            )
        })
        .collect();
    case.scheduler
        .enqueue_many_routed(older_builds)
        .await
        .expect("the older builds enqueue");

    case.connect(W1, w_all()).await;
    let assigned = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("W1 takes the chain-priority build");
    assert_eq!(assigned.job_id(), chain_key);

    let chain_build_id = chain_build.derivation_build;
    case.scheduler
        .prune_pending_builds(move |b| b.derivation_build != chain_build_id)
        .await;
    case.finish().await;
}
