/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};

use chrono::{Duration, NaiveDateTime, Timelike};
use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::{AttemptFailureReason, AttemptOutcome};
use gradient_entity::dispatched_job::DispatchedJobOutcome;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{DispatchedJobId, EvaluationId};
use gradient_entity::worker_registration;
use gradient_fixtures::shape::shape;
use gradient_pool::score::weights::REFERENCE_CORES;
use gradient_pool::score::{ScoreBreakdown, Windowed};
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
        (200, 1),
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
        windowed(2.0, 4.0, 5.0),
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
    worker: &'static str,
    phase: JobPhase,
    nested: bool,
    count: i32,
    paths: i32,
    bytes: i64,
    millis: i64,
    age: Duration,
}

impl TransferSpans {
    async fn insert(&self, case: &SchedulerCase, now: NaiveDateTime) {
        let job = uuid::Uuid::now_v7();
        let at = now - self.age;
        case.db
            .execute(&format!(
                "INSERT INTO dispatched_job (id, kind, evaluation_id, project, worker_id, \
                 queued_at, dispatched_at, score_breakdown, worker_context, job_context, \
                 created_at, finished_at, outcome, worker_elapsed_ms) \
                 VALUES ('{job}', 1, gen_random_uuid(), gen_random_uuid(), '{worker}', '{at}', \
                 '{at}', '{{}}', '{{}}', '{{}}', '{at}', '{at}', 0, {millis})",
                worker = self.worker,
                millis = self.millis,
            ))
            .await;
        case.db
            .execute(&format!(
                "INSERT INTO dispatched_job_phase \
                 (id, dispatched_job, seq, parent_seq, phase, start_ms, end_ms, paths, bytes, \
                 created_at) \
                 SELECT gen_random_uuid(), '{job}', s, {parent_seq}, {phase}, 0, {millis}, \
                 {paths}, {bytes}, '{at}' FROM generate_series(1, {count}) s",
                parent_seq = if self.nested { "0" } else { "NULL::int" },
                phase = self.phase.as_i16(),
                millis = self.millis,
                paths = self.paths,
                bytes = self.bytes,
                count = self.count,
            ))
            .await;
    }
}

#[tokio::test]
async fn m17_transfer_costs_are_measured_per_worker_from_the_last_week() {
    let now = whole_second_now();
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let rows = |worker, phase, paths, bytes, millis| TransferSpans {
        worker,
        phase,
        nested: false,
        count: 200,
        paths,
        bytes,
        millis,
        age: Duration::hours(1),
    };
    for spans in [
        rows(W1, JobPhase::Prefetch, 4, 1_000, 400),
        rows(W1, JobPhase::Prefetch, 10, 100_000_000, 2_000),
        rows(W2, JobPhase::Prefetch, 4, 1_000, 4_000),
        rows(W2, JobPhase::Prefetch, 10, 100_000_000, 60_000),
        rows(W1, JobPhase::Compress, 3, 1_000, 200),
        rows(W1, JobPhase::Compress, 3, 100_000_000, 5_200),
        TransferSpans {
            count: 1_000,
            age: Duration::days(8),
            ..rows(W1, JobPhase::Prefetch, 4, 1_000, 90_000)
        },
        TransferSpans {
            nested: true,
            count: 1_000,
            ..rows(W1, JobPhase::Compress, 1, 1_000, 90_000)
        },
        TransferSpans {
            nested: true,
            count: 10,
            ..rows(W1, JobPhase::NarPush, 1, 10_000_000, 50_000)
        },
    ] {
        spans.insert(&case, now).await;
    }

    let context = case.instance_context(now).await;

    let close = |actual: f64, expected: f64| (actual / expected).ln().abs() < 0.15;
    let downloads = &context.input_download_costs_by_bytes.timings_by_worker;
    let uploads = &context.output_upload_costs.timings_by_worker;
    for (measured, paths, mb, secs) in [
        (downloads[W1], 4.0, 0.001, 0.4),
        (downloads[W1], 10.0, 100.0, 2.0),
        (downloads[W2], 4.0, 0.001, 4.0),
        (downloads[W2], 10.0, 100.0, 60.0),
        (uploads[W1], 1.0, 0.001, 0.2),
        (uploads[W1], 1.0, 100.0, 5.2),
    ] {
        let estimated = measured.estimated_seconds(paths, mb);
        assert!(
            close(estimated, secs),
            "{measured:?} gives {estimated} s instead of {secs} s for {paths} paths and {mb} MB"
        );
    }
    assert!(!uploads.contains_key(W2), "{uploads:?}");
    assert!(
        context
            .substitute_transfer_costs_by_bytes
            .combined_timings
            .is_none()
    );
    let upload_mbps = context.storage_upload_rate_mbps.expect("ten large uploads");
    assert!(close(upload_mbps, 16.0), "{upload_mbps}");
    assert_eq!(context.storage_download_rate_mbps, None);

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
async fn m14_derivation_metric_row_holds_measured_ram_and_advertised_cores_for_successful_build_and_keeps_out_of_memory_sample_unchanged()
 {
    let (a, b) = run_scheduler_case_build_a_then_oom_b_and_return_peak_ram_and_cores_pairs(
        BuildMetrics {
            peak_ram_mb: Some(2 * TEST_WORKER_ADVERTISED_TOTAL_RAM_MB),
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
            Some(2 * TEST_WORKER_ADVERTISED_TOTAL_RAM_MB as i64),
            Some(TEST_WORKER_CPU_CORE_COUNT as i32)
        )],
        "The metric row for A holds the measured RAM, which can exceed the RAM limit of W1 and the nominal core count of W1."
    );
    assert_eq!(
        b,
        vec![(Some(4_000), Some(4))],
        "Tests store the honest out-of-memory sample for B unchanged."
    );
}

#[tokio::test]
async fn m15_out_of_memory_build_metric_row_holds_measured_ram_and_limits_build_core_count_to_advertised_total_and_keeps_honest_success_sample()
 {
    let (a, b) = run_scheduler_case_build_a_then_oom_b_and_return_peak_ram_and_cores_pairs(
        BuildMetrics {
            peak_ram_mb: Some(2_000),
            build_cores: Some(2),
            ..Default::default()
        },
        BuildMetrics {
            peak_ram_mb: Some(2 * TEST_WORKER_ADVERTISED_TOTAL_RAM_MB),
            build_cores: Some(TEST_WORKER_CPU_CORE_COUNT * 64),
            ..Default::default()
        },
    )
    .await;

    assert_eq!(
        b,
        vec![(
            Some(2 * TEST_WORKER_ADVERTISED_TOTAL_RAM_MB as i64),
            Some(TEST_WORKER_CPU_CORE_COUNT as i32)
        )],
        "The metric row for B holds the measured RAM, which can exceed the RAM limit of W1 and the nominal core count of W1."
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
async fn m09_a_missing_input_counts_with_every_path_it_references() {
    let seed = shape()
        .two(EvaluationId::now_v7())
        .add_missing_cached_build_input(A, D, D_OUT)
        .add_missing_cached_build_input(B, N, N_OUT);
    let case = SchedulerCase::start(seed).await;
    case.db
        .execute(&format!(
            "UPDATE cached_path SET \"references\" = '{D_OUT}-d {N_OUT}-n', file_size = 2 \
             WHERE hash = '{D_OUT}'"
        ))
        .await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    for _ in 0..2 {
        case.request_job(W1, JobKind::Build).await;
        case.request_job(W2, JobKind::Build).await;
    }

    assert_eq!(
        read_open_assignment_missing_count_and_nar_size_for_job_key(&case, &a).await,
        (Some(2), Some(10)),
        "the input of build:A and the path it references"
    );
    assert_eq!(
        read_open_assignment_missing_count_and_nar_size_for_job_key(&case, &b).await,
        (Some(1), Some(5))
    );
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
                crate::jobs::PendingJob::Compute(build),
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
