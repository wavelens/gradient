/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::EvaluationId;
use gradient_fixtures::shape::{Shape, shape};
use gradient_pool::session_port::SessionSignal;
use gradient_wire::types::{BuildOutput, DiscoveredDerivation, Job, JobKind};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::Interest;
use tracing::{Event, Metadata, Subscriber};

use super::{
    ARM, CaseShapes, SchedulerCase, attr_of, drv, eval_key, lock, output_nar, w_all,
    w_network_eval, with_attr,
};
use crate::jobs::Assignment;

const BUILD_WORKER: &str = "w1";
const EVAL_WORKER: &str = "e1";
const READY_BUILDS: usize = 2_000;
const WORKER_SLOTS: u32 = 32;
const EVAL_RESULT_DERIVATIONS: usize = 5_000;
const EVAL_RESULT_BATCH: usize = 500;
const BUILDING_EVALUATIONS: usize = 50;
const BUILDS_PER_EVALUATION: usize = 40;
const BUILDING_PER_EVALUATION: usize = 5;
const PASS_REPEATS: usize = 5;
const CHAIN_LENGTH: usize = 200;
const POLL: Duration = Duration::from_micros(500);
const TIMED_SPANS: &[&str] = &[
    "request_and_claim_assignment",
    "claim_dispatch",
    "flush",
    "transact_once",
    "record_one",
    "commit_nars",
];

fn nix_hash(kind: char, index: usize) -> String {
    format!("{kind}{index:031}")
}

fn package_path(kind: char, index: usize) -> String {
    format!("{}-p{kind}{index}.drv", nix_hash(kind, index))
}

fn ready_builds(shape: Shape, evaluation: EvaluationId, count: usize) -> Shape {
    (0..count).fold(
        shape
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Building),
        |shape, i| shape.startable(&package_path('a', i), &nix_hash('b', i)),
    )
}

fn instant_outputs(assignment: &Assignment) -> Vec<BuildOutput> {
    let Job::Build(build) = &assignment.job else {
        panic!("a build job, got {:?}", assignment.job);
    };
    build
        .build
        .outputs
        .iter()
        .map(|output| BuildOutput {
            name: output.name.clone(),
            store_path: output.path.clone(),
            hash: output
                .path
                .trim_start_matches("/nix/store/")
                .split_once('-')
                .map_or_else(String::new, |(hash, _)| hash.to_owned()),
            nar_size: Some(5),
            nar_hash: Some("sha256:def".into()),
            products: Vec::new(),
        })
        .collect()
}

#[derive(Default)]
struct Samples(Mutex<Vec<Duration>>);

impl Samples {
    async fn time<T>(&self, work: impl Future<Output = T>) -> T {
        let started = Instant::now();
        let out = work.await;
        lock(&self.0).push(started.elapsed());
        out
    }

    fn take(&self) -> Vec<Duration> {
        std::mem::take(&mut *lock(&self.0))
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "the quantile index is rounded and lies inside the sample list"
)]
fn describe(samples: &[Duration]) -> String {
    if samples.is_empty() {
        return "n=0".into();
    }
    let mut sorted = samples.to_vec();
    sorted.sort();
    let at = |q: f64| sorted[((sorted.len() - 1) as f64 * q).round() as usize];
    let total: Duration = sorted.iter().sum();
    format!(
        "n={} mean={:.2}ms p50={:.2}ms p90={:.2}ms p99={:.2}ms max={:.2}ms total={:.0}ms",
        sorted.len(),
        ms(total) / sorted.len() as f64,
        ms(at(0.5)),
        ms(at(0.9)),
        ms(at(0.99)),
        ms(at(1.0)),
        ms(total)
    )
}

#[derive(Default)]
struct SpanClock {
    next: AtomicU64,
    open: Mutex<HashMap<u64, (&'static str, Instant, usize)>>,
    closed: Mutex<HashMap<&'static str, Vec<Duration>>>,
}

static SPAN_CLOCK: LazyLock<SpanClock> = LazyLock::new(SpanClock::default);
static SPAN_CLOCK_INSTALLED: LazyLock<bool> = LazyLock::new(|| {
    tracing::subscriber::set_global_default(SpanClockSubscriber(&SPAN_CLOCK)).is_ok()
});

struct SpanClockSubscriber(&'static SpanClock);

fn timed(metadata: &Metadata<'_>) -> bool {
    metadata.is_span()
        && metadata.target().starts_with("gradient")
        && TIMED_SPANS.contains(&metadata.name())
}

impl Subscriber for SpanClockSubscriber {
    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        if timed(metadata) {
            Interest::always()
        } else {
            Interest::never()
        }
    }

    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        timed(metadata)
    }

    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        Some(tracing::level_filters::LevelFilter::DEBUG)
    }

    fn new_span(&self, span: &Attributes<'_>) -> Id {
        let id = self.0.next.fetch_add(1, Ordering::Relaxed) + 1;
        lock(&self.0.open).insert(id, (span.metadata().name(), Instant::now(), 1));
        Id::from_u64(id)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, _: &Event<'_>) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}

    fn clone_span(&self, id: &Id) -> Id {
        if let Some(open) = lock(&self.0.open).get_mut(&id.into_u64()) {
            open.2 += 1;
        }
        id.clone()
    }

    fn try_close(&self, id: Id) -> bool {
        let mut open = lock(&self.0.open);
        let Some(entry) = open.get_mut(&id.into_u64()) else {
            return false;
        };
        entry.2 -= 1;
        if entry.2 > 0 {
            return false;
        }
        let (name, started, _) = open.remove(&id.into_u64()).expect("the span is open");
        drop(open);
        lock(&self.0.closed)
            .entry(name)
            .or_default()
            .push(started.elapsed());
        true
    }
}

fn span_report(label: &str) {
    if !*SPAN_CLOCK_INSTALLED {
        println!("THROUGHPUT {label} spans: another global tracing subscriber is installed");
        return;
    }
    let closed = std::mem::take(&mut *lock(&SPAN_CLOCK.closed));
    for name in TIMED_SPANS {
        if let Some(samples) = closed.get(name) {
            println!("THROUGHPUT {label} span {name}: {}", describe(samples));
        }
    }
}

fn reset_spans() {
    let _ = *SPAN_CLOCK_INSTALLED;
    lock(&SPAN_CLOCK.closed).clear();
}

#[expect(
    clippy::disallowed_methods,
    reason = "the measurement reads Postgres statistics views that no entity covers"
)]
fn statistics_query(sql: &str) -> Statement {
    Statement::from_string(DbBackend::Postgres, sql)
}

async fn scalar(conn: &DatabaseConnection, sql: &str) -> Option<i64> {
    let row = conn.query_one_raw(statistics_query(sql)).await.ok()??;
    row.try_get_by_index::<i64>(0).ok()
}

struct DbCounters {
    commits: i64,
    xids: i64,
}

async fn db_counters(conn: &DatabaseConnection) -> DbCounters {
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let _ = conn
        .execute_raw(statistics_query("SELECT pg_stat_clear_snapshot()"))
        .await;
    DbCounters {
        commits: scalar(
            conn,
            "SELECT xact_commit FROM pg_stat_database WHERE datname = current_database()",
        )
        .await
        .unwrap_or(-1),
        xids: scalar(
            conn,
            "SELECT pg_snapshot_xmax(pg_current_snapshot())::text::bigint",
        )
        .await
        .unwrap_or(-1),
    }
}

async fn statements_reset(conn: &DatabaseConnection) -> bool {
    let run = |sql: &'static str| conn.execute_raw(statistics_query(sql));
    run("CREATE EXTENSION IF NOT EXISTS pg_stat_statements")
        .await
        .is_ok()
        && run("SELECT pg_stat_statements_reset()").await.is_ok()
}

async fn statements_report(conn: &DatabaseConnection, label: &str, per: usize) {
    const OWN_DB: &str = "dbid = (SELECT oid FROM pg_database WHERE datname = current_database())";
    let totals = format!(
        "SELECT sum(calls)::bigint AS calls, sum(total_exec_time)::float8 AS ms FROM pg_stat_statements WHERE {OWN_DB}"
    );
    if let Ok(Some(row)) = conn.query_one_raw(statistics_query(&totals)).await {
        let calls: i64 = row.try_get("", "calls").unwrap_or(0);
        let total: f64 = row.try_get("", "ms").unwrap_or(0.0);
        println!(
            "THROUGHPUT {label} statements: calls={calls} ({:.1}/assignment) exec={total:.0}ms ({:.3}ms/assignment)",
            calls as f64 / per as f64,
            total / per as f64
        );
    } else {
        println!("THROUGHPUT {label} statements: pg_stat_statements is not loaded");
        return;
    }
    for order in ["calls", "total_exec_time"] {
        let top = format!(
            "SELECT calls, total_exec_time::float8 AS ms, rows, left(regexp_replace(query, '\\s+', ' ', 'g'), 140) AS q \
             FROM pg_stat_statements WHERE {OWN_DB} ORDER BY {order} DESC LIMIT 10"
        );
        let rows = conn
            .query_all_raw(statistics_query(&top))
            .await
            .unwrap_or_default();
        for row in rows {
            let calls: i64 = row.try_get("", "calls").unwrap_or(0);
            let total: f64 = row.try_get("", "ms").unwrap_or(0.0);
            let returned: i64 = row.try_get("", "rows").unwrap_or(0);
            let query: String = row.try_get("", "q").unwrap_or_default();
            println!(
                "THROUGHPUT {label} top-by-{order}: {:.2}/asg calls={calls} total={total:.0}ms mean={:.3}ms rows={returned} | {query}",
                calls as f64 / per as f64,
                total / calls.max(1) as f64
            );
        }
    }
}

struct Measured {
    db_before: DbCounters,
}

async fn measure_start(case: &SchedulerCase) -> Measured {
    let conn = case.db.connection();
    let db_before = db_counters(&conn).await;
    statements_reset(&conn).await;
    reset_spans();
    Measured { db_before }
}

async fn measure_end(case: &SchedulerCase, measured: Measured, label: &str, assignments: usize) {
    let conn = case.db.connection();
    let after = db_counters(&conn).await;
    println!(
        "THROUGHPUT {label} db: xact_commit={} ({:.2}/assignment) write_xids={} ({:.2}/assignment)",
        after.commits - measured.db_before.commits,
        (after.commits - measured.db_before.commits) as f64 / assignments as f64,
        after.xids - measured.db_before.xids,
        (after.xids - measured.db_before.xids) as f64 / assignments as f64,
    );
    statements_report(&conn, label, assignments).await;
    span_report(label);
}

struct WorkerSession {
    serial: tokio::sync::Mutex<()>,
    request: Samples,
    building: Samples,
    output: Samples,
    complete: Samples,
    assigned: AtomicUsize,
}

impl WorkerSession {
    fn new() -> Self {
        Self {
            serial: tokio::sync::Mutex::new(()),
            request: Samples::default(),
            building: Samples::default(),
            output: Samples::default(),
            complete: Samples::default(),
            assigned: AtomicUsize::new(0),
        }
    }

    async fn request(&self, case: &SchedulerCase) -> Option<Assignment> {
        let _serial = self.serial.lock().await;
        let assignment = self
            .request
            .time(case.request_job(BUILD_WORKER, JobKind::Build))
            .await;
        if assignment.is_some() {
            self.assigned.fetch_add(1, Ordering::Relaxed);
        }
        assignment
    }

    async fn finish_instantly(&self, case: &SchedulerCase, assignment: &Assignment) {
        let key = assignment.job_id();
        {
            let _serial = self.serial.lock().await;
            self.building
                .time(case.report_building(BUILD_WORKER, key))
                .await;
        }
        {
            let _serial = self.serial.lock().await;
            self.output
                .time(case.report_build_output(
                    BUILD_WORKER,
                    key,
                    instant_outputs(assignment),
                    false,
                    None,
                ))
                .await;
        }
        let _serial = self.serial.lock().await;
        self.complete
            .time(case.complete(BUILD_WORKER, key, assignment.assignment_id(), Vec::new(), 0))
            .await;
    }

    async fn slot(&self, case: &SchedulerCase, total: usize) {
        let mut idle_since: Option<Instant> = None;
        while self.assigned.load(Ordering::Relaxed) < total {
            match self.request(case).await {
                Some(assignment) => {
                    idle_since = None;
                    self.finish_instantly(case, &assignment).await;
                }
                None if idle_since.is_some_and(|at| at.elapsed() > Duration::from_secs(2)) => {
                    return;
                }
                None => {
                    idle_since.get_or_insert_with(Instant::now);
                    tokio::time::sleep(POLL).await;
                }
            }
        }
    }

    async fn instant_worker(&self, case: &SchedulerCase, total: usize) {
        futures::future::join_all((0..WORKER_SLOTS).map(|_| self.slot(case, total))).await;
    }

    fn report(&self, label: &str, wall: Duration) {
        let assigned = self.assigned.load(Ordering::Relaxed);
        let requests = self.request.take();
        println!(
            "THROUGHPUT {label}: assigned={assigned} wall={:.0}ms rate={:.1}/s",
            ms(wall),
            assigned as f64 / wall.as_secs_f64()
        );
        let tenth = requests.len() / 10;
        println!("THROUGHPUT {label} request_job: {}", describe(&requests));
        if tenth > 0 {
            println!(
                "THROUGHPUT {label} request_job first10%: {}",
                describe(&requests[..tenth])
            );
            println!(
                "THROUGHPUT {label} request_job last10%: {}",
                describe(&requests[requests.len() - tenth..])
            );
        }
        println!(
            "THROUGHPUT {label} report_building: {}",
            describe(&self.building.take())
        );
        println!(
            "THROUGHPUT {label} report_build_output: {}",
            describe(&self.output.take())
        );
        println!(
            "THROUGHPUT {label} complete: {}",
            describe(&self.complete.take())
        );
    }
}

async fn ready_case(builds: usize) -> SchedulerCase {
    let case = SchedulerCase::start(ready_builds(shape(), EvaluationId::now_v7(), builds)).await;
    case.connect(BUILD_WORKER, w_all().slots(WORKER_SLOTS))
        .await;
    let admitted = Instant::now();
    case.admit_startable_moves().await;
    println!(
        "THROUGHPUT admission of {builds} builds: {:.0}ms",
        ms(admitted.elapsed())
    );
    case
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "measurement, run explicitly"]
async fn m1a_assignment_throughput_with_instant_completion() {
    let case = ready_case(READY_BUILDS).await;
    let session = WorkerSession::new();
    let measured = measure_start(&case).await;
    let started = Instant::now();
    session.instant_worker(&case, READY_BUILDS).await;
    let wall = started.elapsed();
    session.report("m1a", wall);
    measure_end(
        &case,
        measured,
        "m1a",
        session.assigned.load(Ordering::Relaxed),
    )
    .await;
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "measurement, run explicitly"]
async fn m1b_pure_claim_cost_until_slots_are_full() {
    let case = ready_case(READY_BUILDS).await;
    let session = WorkerSession::new();
    let claims = Samples::default();
    let mut assigned = 0;
    let measured = measure_start(&case).await;
    while assigned < READY_BUILDS {
        let mut round = Vec::new();
        let filled = Instant::now();
        while round.len() < WORKER_SLOTS as usize {
            match session.request(&case).await {
                Some(assignment) => round.push(assignment),
                None => break,
            }
        }
        lock(&claims.0).push(filled.elapsed());
        if round.is_empty() {
            break;
        }
        assigned += round.len();
        for assignment in &round {
            session.finish_instantly(&case, assignment).await;
        }
    }
    let requests = lock(&session.request.0).clone();
    let claiming: Duration = requests.iter().sum();
    println!(
        "THROUGHPUT m1b: assigned={assigned} claim_time={:.0}ms claim_rate={:.1}/s",
        ms(claiming),
        assigned as f64 / claiming.as_secs_f64()
    );
    println!("THROUGHPUT m1b fill 32 slots: {}", describe(&claims.take()));
    session.report("m1b(all messages)", claiming);
    measure_end(&case, measured, "m1b", assigned).await;
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

async fn uploaded_eval_result(
    case: &SchedulerCase,
    evaluation: EvaluationId,
) -> Vec<DiscoveredDerivation> {
    let project = case.db.project_of(evaluation).await;
    let upload = |i: usize| async move {
        let path = package_path('c', i);
        let mut reported = with_attr(drv(&path, &[]), &attr_of(&path));
        reported.architecture = ARM.into();
        case.upload_reported_derivation_as_evaluation_project_worker(project, &reported)
            .await
    };
    let first = upload(0).await;
    let rest: Vec<_> = futures::stream::iter(1..EVAL_RESULT_DERIVATIONS)
        .map(upload)
        .buffered(16)
        .collect()
        .await;
    std::iter::once(first).chain(rest).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "measurement, run explicitly"]
async fn m2_assignment_throughput_while_an_eval_result_is_recorded() {
    let evaluation = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        ready_builds(shape(), EvaluationId::now_v7(), READY_BUILDS).evalq(evaluation),
    )
    .await;
    case.connect(EVAL_WORKER, w_network_eval()).await;
    case.evalrun(EVAL_WORKER, evaluation).await;
    let key = eval_key(evaluation);
    case.advance_evaluation(EVAL_WORKER, &key, EvaluationStatus::EvaluatingDerivation)
        .await;
    let uploading = Instant::now();
    let derivations = uploaded_eval_result(&case, evaluation).await;
    println!(
        "THROUGHPUT m2 upload of {EVAL_RESULT_DERIVATIONS} derivation files (untimed): {:.0}ms",
        ms(uploading.elapsed())
    );
    case.connect(BUILD_WORKER, w_all().slots(WORKER_SLOTS))
        .await;
    case.admit_startable_moves().await;

    let session = WorkerSession::new();
    let batches = Samples::default();
    let measured = measure_start(&case).await;
    let started = Instant::now();
    let recorder = async {
        for batch in derivations.chunks(EVAL_RESULT_BATCH) {
            let recorded = batches
                .time(case.scheduler.handle_eval_result(
                    &key,
                    batch.to_vec(),
                    Vec::new(),
                    Vec::new(),
                ))
                .await;
            if let Err(e) = recorded {
                println!("THROUGHPUT m2 eval batch failed: {e:#}");
            }
        }
        started.elapsed()
    };
    let (_, recorded_in) = futures::join!(session.instant_worker(&case, READY_BUILDS), recorder);
    let wall = started.elapsed();
    session.report("m2", wall);
    println!(
        "THROUGHPUT m2 eval result: recorded in {:.0}ms; batch {}",
        ms(recorded_in),
        describe(&batches.take()),
    );
    measure_end(
        &case,
        measured,
        "m2",
        session.assigned.load(Ordering::Relaxed),
    )
    .await;
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

async fn median_of<F: Future>(label: &str, mut step: impl FnMut() -> F) {
    let mut samples = Vec::new();
    for _ in 0..PASS_REPEATS {
        let started = Instant::now();
        step().await;
        samples.push(started.elapsed());
    }
    println!("THROUGHPUT m3 {label}: {}", describe(&samples));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "measurement, run explicitly"]
async fn m3_dispatch_pass_steps_with_fifty_building_evaluations() {
    let seeded = (0..BUILDING_EVALUATIONS).fold(shape(), |shape, e| {
        (0..BUILDS_PER_EVALUATION).fold(
            shape
                .evaluation(EvaluationId::now_v7())
                .evaluation_status(EvaluationStatus::Building),
            |shape, b| {
                let i = e * BUILDS_PER_EVALUATION + b;
                shape.startable(&package_path('a', i), &nix_hash('b', i))
            },
        )
    });
    let case = SchedulerCase::start(seeded).await;
    let building =
        u32::try_from(BUILDING_EVALUATIONS * BUILDING_PER_EVALUATION).unwrap_or(u32::MAX);
    case.connect(BUILD_WORKER, w_all().slots(building)).await;
    case.admit_startable_moves().await;
    let mut started_builds = 0;
    while let Some(assignment) = case.request_job(BUILD_WORKER, JobKind::Build).await {
        case.report_building(BUILD_WORKER, assignment.job_id())
            .await;
        started_builds += 1;
    }
    println!(
        "THROUGHPUT m3 seeded: {BUILDING_EVALUATIONS} evaluations, {started_builds} builds building"
    );

    let scheduler = Arc::clone(&case.scheduler);
    let s = &scheduler;
    median_of("admit_startable_moves (no moves)", || async {
        crate::loops::admit_startable_moves(s)
            .await
            .expect("admission runs");
    })
    .await;
    median_of(
        "build history refresh (reestimate_pending part 1)",
        || async {
            s.scoring
                .build_history
                .refresh(&s.db.worker_db)
                .await
                .expect("history refresh");
            let _ = s.scoring.build_history.take_changes();
        },
    )
    .await;
    median_of("settle_input_waits", || async {
        s.settle_input_waits().await.expect("input waits settle");
    })
    .await;
    median_of("refresh_waiting_state", || async {
        s.refresh_waiting_state()
            .await
            .expect("waiting state refreshes");
    })
    .await;
    median_of("settle_import_waits", || async {
        s.settle_import_waits().await.expect("import waits settle");
    })
    .await;
    median_of("recover_drv_stuck_evals", || async {
        crate::waiting_state::recover_drv_stuck_evals(s)
            .await
            .expect("recovery runs");
    })
    .await;
    median_of("build_assign_pass (kick, nothing new)", || async {
        crate::loops::build_assign_pass(s, false, false).await;
    })
    .await;
    median_of("build_assign_pass (timer tick with resync)", || async {
        crate::loops::build_assign_pass(s, true, true).await;
    })
    .await;

    let mut with_new = Vec::new();
    for round in 0..PASS_REPEATS {
        let offset = 900_000 + round * BUILDS_PER_EVALUATION;
        let fresh = (0..BUILDS_PER_EVALUATION).fold(
            shape()
                .evaluation(EvaluationId::now_v7())
                .evaluation_status(EvaluationStatus::Building),
            |shape, b| shape.startable(&package_path('a', offset + b), &nix_hash('b', offset + b)),
        );
        case.seed(fresh).await;
        let started = Instant::now();
        crate::loops::build_assign_pass(s, false, false).await;
        with_new.push(started.elapsed());
    }
    println!(
        "THROUGHPUT m3 build_assign_pass (kick, {BUILDS_PER_EVALUATION} new startable builds): {}",
        describe(&with_new)
    );
    drop(scheduler);
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

fn chain_of_builds(evaluation: EvaluationId) -> Shape {
    (0..CHAIN_LENGTH).rev().fold(
        shape()
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Building),
        |shape, i| {
            let path = package_path('a', i);
            let declared = shape
                .derivation(&path)
                .walked()
                .probed()
                .drv_cached()
                .job()
                .output(&nix_hash('b', i));
            let declared = if i + 1 == CHAIN_LENGTH {
                declared.entry_point(&attr_of(&path))
            } else {
                declared
            };
            if i == 0 {
                declared.build_status(gradient_entity::build::BuildStatus::Queued)
            } else {
                declared.depends_on(&package_path('a', i - 1))
            }
        },
    )
}

async fn next_assignment(case: &SchedulerCase) -> Assignment {
    if let Some(assignment) = case.request_job(BUILD_WORKER, JobKind::Build).await {
        return assignment;
    }
    let waiting = Instant::now();
    loop {
        assert!(
            waiting.elapsed() < Duration::from_secs(30),
            "the dependent build is not handed out within 30 s"
        );
        for signal in case.signals(BUILD_WORKER) {
            if matches!(signal, SessionSignal::JobsAvailableForRequestedKinds { .. })
                && let Some(assignment) = case
                    .fulfill_job_request_for_live_idle_slot(BUILD_WORKER, JobKind::Build)
                    .await
            {
                return assignment;
            }
        }
        tokio::time::sleep(POLL).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "measurement, run explicitly"]
async fn m4_dependency_hop_latency_on_a_chain_of_two_hundred_builds() {
    let case = SchedulerCase::start(chain_of_builds(EvaluationId::now_v7())).await;
    case.connect(BUILD_WORKER, w_all().slots(1)).await;
    let mut keys = Vec::new();
    for i in 0..CHAIN_LENGTH {
        keys.push(case.key(&package_path('a', i)).await);
    }

    let kicked = Arc::new(tokio::sync::Notify::new());
    let stop = Arc::new(AtomicBool::new(false));
    let passes = Arc::new(Samples::default());
    {
        let kicked = Arc::clone(&kicked);
        let build_kick = case.scheduler.build_kick.clone();
        case.ctx.memory.startable_set.on_move(move || {
            build_kick.kick();
            kicked.notify_one();
        });
    }
    let dispatcher = {
        let (scheduler, kicked, stop, passes) = (
            Arc::clone(&case.scheduler),
            Arc::clone(&kicked),
            Arc::clone(&stop),
            Arc::clone(&passes),
        );
        case.shutdown.spawn(async move {
            while !stop.load(Ordering::Relaxed) {
                if tokio::time::timeout(Duration::from_millis(100), kicked.notified())
                    .await
                    .is_err()
                {
                    continue;
                }
                passes
                    .time(crate::loops::build_assign_pass(&scheduler, false, false))
                    .await;
            }
        })
    };
    kicked.notify_one();

    let (mut to_pending, mut to_assigned, mut completing) = (Vec::new(), Vec::new(), Vec::new());
    let first = next_assignment(&case).await;
    assert_eq!(first.job_id(), keys[0], "the chain starts at its leaf");
    let uploading = Samples::default();
    let measured = measure_start(&case).await;
    let chain_started = Instant::now();
    let mut current = first;
    for (built, next_key) in keys[1..].iter().enumerate() {
        let key = current.job_id().to_owned();
        case.report_building(BUILD_WORKER, &key).await;
        uploading
            .time(case.commit_nar(output_nar(&package_path('a', built), &nix_hash('b', built))))
            .await;
        case.report_build_output(BUILD_WORKER, &key, instant_outputs(&current), false, None)
            .await;
        let reported = Instant::now();
        let assigned = AtomicBool::new(false);
        let worker = async {
            case.complete(BUILD_WORKER, &key, current.assignment_id(), Vec::new(), 0)
                .await;
            completing.push(reported.elapsed());
            let next = next_assignment(&case).await;
            assigned.store(true, Ordering::Relaxed);
            (next, reported.elapsed())
        };
        let watcher = async {
            while !assigned.load(Ordering::Relaxed) {
                if case.pending(next_key).await {
                    return Some(reported.elapsed());
                }
                tokio::time::sleep(POLL).await;
            }
            None
        };
        let ((next, assigned_after), pending_after) = futures::join!(worker, watcher);
        assert_eq!(next.job_id(), next_key, "the dependent is the next job");
        to_pending.push(pending_after.unwrap_or(assigned_after));
        to_assigned.push(assigned_after);
        current = next;
    }
    let chain = chain_started.elapsed();
    stop.store(true, Ordering::Relaxed);
    kicked.notify_one();
    let _ = dispatcher.await;

    println!(
        "THROUGHPUT m4: hops={} chain={:.0}ms per_hop={:.2}ms",
        to_assigned.len(),
        ms(chain),
        ms(chain) / to_assigned.len() as f64
    );
    println!(
        "THROUGHPUT m4 output upload commit (before the hop): {}",
        describe(&uploading.take())
    );
    println!("THROUGHPUT m4 completion call: {}", describe(&completing));
    println!(
        "THROUGHPUT m4 completion reported -> dependent pending: {}",
        describe(&to_pending)
    );
    println!(
        "THROUGHPUT m4 completion reported -> dependent assigned: {}",
        describe(&to_assigned)
    );
    println!(
        "THROUGHPUT m4 dispatch passes: {}",
        describe(&passes.take())
    );
    measure_end(&case, measured, "m4", to_assigned.len()).await;
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}
