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
const BUSY_WORKER: &str = "w2";
const BUSY_WORKER_SLOTS: u32 = 250;
const BUSY_EVALUATIONS: usize = 50;
const BUSY_BUILDS_PER_EVALUATION: usize = 40;
const WAITING_EVALUATIONS: usize = 20;
const WAITING_BUILDS_PER_EVALUATION: usize = 40;
const MISSING_FEATURE: &str = "kvm";
const HISTORY_SAMPLES: usize = 39_789;
const HISTORY_GROUPS: usize = 5_090;
const HISTORY_WINDOW: Duration = Duration::from_secs(89 * 24 * 3600);
const POLL: Duration = Duration::from_micros(500);
const TIMED_SPANS: &[&str] = &[
    "request_and_claim_assignment",
    "claim_dispatch",
    "flush",
    "transact_once",
    "apply_batch",
    "commit_nars",
    "eval_stream_completed",
    "repair_build_graph",
];

fn nix_hash(kind: char, index: usize) -> String {
    format!("{kind}{index:031}")
}

pub(super) fn package_path(kind: char, index: usize) -> String {
    format!("{}-p{kind}{index}.drv", nix_hash(kind, index))
}

pub(super) fn ready_builds(shape: Shape, evaluation: EvaluationId, count: usize) -> Shape {
    (0..count).fold(
        shape
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Building),
        |shape, i| shape.startable(&package_path('a', i), &nix_hash('b', i)),
    )
}

fn instant_outputs(assignment: &Assignment) -> Vec<BuildOutput> {
    let Job::Compute(build) = &assignment.job else {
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
                    EVAL_WORKER,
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

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "measurement, run explicitly"]
async fn m6_foreground_wait_behind_the_evaluation_end_of_a_large_closure() {
    let evaluation = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(evaluation)).await;
    case.connect(EVAL_WORKER, w_network_eval()).await;
    case.evalrun(EVAL_WORKER, evaluation).await;
    let key = eval_key(evaluation);
    case.advance_evaluation(EVAL_WORKER, &key, EvaluationStatus::EvaluatingDerivation)
        .await;
    let derivations = uploaded_eval_result(&case, evaluation).await;
    for batch in derivations.chunks(EVAL_RESULT_BATCH) {
        case.scheduler
            .handle_eval_result(EVAL_WORKER, &key, batch.to_vec(), Vec::new(), Vec::new())
            .await
            .expect("the batch is recorded");
    }
    let graph = &case.scheduler.graph;
    let foreground = || graph.upstream_probed(vec![gradient_entity::ids::DerivationId::now_v7()]);
    let idle = Instant::now();
    foreground().await.expect("the writer answers");
    let idle = idle.elapsed();

    reset_spans();
    let ended = AtomicBool::new(false);
    let started = Instant::now();
    let completed = async {
        graph
            .transition(gradient_graph::Transition::EvalStreamCompleted { evaluation })
            .await
            .expect("the evaluation end is written");
        ended.store(true, Ordering::Relaxed);
        started.elapsed()
    };
    let waits = async {
        let mut waits = Vec::new();
        while !ended.load(Ordering::Relaxed) {
            let sent = Instant::now();
            foreground().await.expect("the writer answers");
            waits.push(sent.elapsed());
        }
        waits
    };
    let (completed, waits) = futures::join!(completed, waits);
    println!(
        "THROUGHPUT m6 {EVAL_RESULT_DERIVATIONS} derivations: evaluation end took {:.0}ms; foreground messages sent meanwhile {} (idle writer {:.1}ms)",
        ms(completed),
        describe(&waits),
        ms(idle),
    );
    span_report("m6");
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

async fn median_of<F: Future>(test: &str, label: &str, mut step: impl FnMut() -> F) {
    let mut samples = Vec::new();
    for _ in 0..PASS_REPEATS {
        let started = Instant::now();
        step().await;
        samples.push(started.elapsed());
    }
    println!("THROUGHPUT {test} {label}: {}", describe(&samples));
}

async fn time_pass_steps(s: &crate::Scheduler, test: &str) {
    median_of(test, "admit_startable_moves (no moves)", || async {
        crate::loops::admit_startable_moves(s)
            .await
            .expect("admission runs");
    })
    .await;
    median_of(test, "build history refresh", || async {
        s.scoring
            .refresh_build_history(&s.db.worker_db)
            .await
            .expect("history refresh");
        let _ = s.scoring.build_history.take_changes();
    })
    .await;
    median_of(test, "settle_input_waits", || async {
        s.settle_input_waits().await.expect("input waits settle");
    })
    .await;
    median_of(test, "refresh_waiting_state", || async {
        s.refresh_waiting_state()
            .await
            .expect("waiting state refreshes");
    })
    .await;
    median_of(test, "settle_import_waits", || async {
        s.settle_import_waits().await.expect("import waits settle");
    })
    .await;
    median_of(test, "recover_drv_stuck_evals", || async {
        crate::waiting_state::recover_drv_stuck_evals(s)
            .await
            .expect("recovery runs");
    })
    .await;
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
    time_pass_steps(s, "m3").await;
    median_of("m3", "build_kick_pass (nothing new)", || async {
        crate::loops::build_kick_pass(s).await;
    })
    .await;
    median_of("m3", "build_timer_pass (with resync)", || async {
        crate::loops::build_timer_pass(s, true).await;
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
        crate::loops::build_kick_pass(s).await;
        with_new.push(started.elapsed());
    }
    println!(
        "THROUGHPUT m3 build_kick_pass ({BUILDS_PER_EVALUATION} new startable builds): {}",
        describe(&with_new)
    );
    drop(scheduler);
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

fn chain_of_builds(base: Shape, evaluation: EvaluationId) -> Shape {
    (0..CHAIN_LENGTH).rev().fold(
        base.evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Building),
        |shape, i| {
            let path = package_path('a', i);
            let declared = shape
                .derivation(&path)
                .inputs_recorded()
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

async fn await_and_claim_assignment(case: &SchedulerCase) -> Assignment {
    let waiting = Instant::now();
    loop {
        let has_assignment = lock(&case.assignment_receivers)
            .get(BUILD_WORKER)
            .is_some_and(|receiver| !receiver.is_empty());
        if has_assignment {
            let assignment = case.next_assignment(BUILD_WORKER).await;
            return case
                .claim_picked_assignments(BUILD_WORKER, vec![assignment])
                .await
                .pop()
                .expect("The scheduler claimed the selected job assignment.");
        }
        if waiting.elapsed() >= Duration::from_secs(30) {
            let decisions: Vec<_> = case
                .scheduler
                .recent_decisions()
                .await
                .into_iter()
                .filter(|d| d.worker_id == BUILD_WORKER)
                .take(3)
                .map(|d| (d.at, d.winner, d.candidates.len()))
                .collect();
            let counts = case.scheduler.counts().await.map(|c| c.pending);
            panic!(
                "the dependent build is not handed out within 30 s: pending={counts:?} decisions={decisions:?}"
            );
        }
        tokio::time::sleep(POLL).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "measurement, run explicitly"]
async fn m4_dependency_hop_latency_on_a_chain_of_two_hundred_builds() {
    let case = SchedulerCase::start(chain_of_builds(shape(), EvaluationId::now_v7())).await;
    case.connect(BUILD_WORKER, w_all().slots(1)).await;
    let keys = chain_keys(&case).await;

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
                passes.time(crate::loops::build_kick_pass(&scheduler)).await;
            }
        })
    };
    kicked.notify_one();

    let measured = measure_start(&case).await;
    let hops = walk_chain(&case, &keys, "m4").await;
    stop.store(true, Ordering::Relaxed);
    kicked.notify_one();
    let _ = dispatcher.await;
    println!(
        "THROUGHPUT m4 dispatch passes: {}",
        describe(&passes.take())
    );
    measure_end(&case, measured, "m4", hops).await;
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

async fn chain_keys(case: &SchedulerCase) -> Vec<String> {
    let mut keys = Vec::new();
    for i in 0..CHAIN_LENGTH {
        keys.push(case.key(&package_path('a', i)).await);
    }
    keys
}

async fn walk_chain(case: &SchedulerCase, keys: &[String], label: &str) -> usize {
    let (mut to_pending, mut to_assigned, mut completing) = (Vec::new(), Vec::new(), Vec::new());
    case.scheduler
        .update_job_limit(BUILD_WORKER, JobKind::Build, 1)
        .await;
    let first = await_and_claim_assignment(case).await;
    assert_eq!(first.job_id(), keys[0], "the chain starts at its leaf");
    let uploading = Samples::default();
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
            let next = await_and_claim_assignment(case).await;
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

    println!(
        "THROUGHPUT {label}: hops={} chain={:.0}ms per_hop={:.2}ms",
        to_assigned.len(),
        ms(chain),
        ms(chain) / to_assigned.len() as f64
    );
    println!(
        "THROUGHPUT {label} output upload commit (before the hop): {}",
        describe(&uploading.take())
    );
    println!(
        "THROUGHPUT {label} completion call: {}",
        describe(&completing)
    );
    println!(
        "THROUGHPUT {label} completion reported -> dependent pending: {}",
        describe(&to_pending)
    );
    println!(
        "THROUGHPUT {label} completion reported -> dependent assigned: {}",
        describe(&to_assigned)
    );
    to_assigned.len()
}

fn busy_evaluation(index: usize) -> Shape {
    (0..BUSY_BUILDS_PER_EVALUATION).fold(
        shape()
            .evaluation(EvaluationId::now_v7())
            .evaluation_status(EvaluationStatus::Building),
        |shape, b| {
            let i = index * BUSY_BUILDS_PER_EVALUATION + b;
            shape
                .startable(&package_path('q', i), &nix_hash('r', i))
                .system(ARM)
                .derivation(&package_path('f', i))
                .inputs_recorded()
                .probed()
                .drv_cached()
                .job()
                .output(&nix_hash('g', i))
                .system(ARM)
                .entry_point(&attr_of(&package_path('f', i)))
                .depends_on(&package_path('q', i))
        },
    )
}

fn evaluations_waiting_for_a_missing_feature() -> Shape {
    (0..WAITING_EVALUATIONS).fold(shape(), |shape, index| {
        (0..WAITING_BUILDS_PER_EVALUATION).fold(
            shape
                .evaluation(EvaluationId::now_v7())
                .evaluation_status(EvaluationStatus::Building),
            |shape, b| {
                let i = index * WAITING_BUILDS_PER_EVALUATION + b;
                shape
                    .startable(&package_path('w', i), &nix_hash('x', i))
                    .feature(MISSING_FEATURE)
            },
        )
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "the measurement seeds production-sized build history in one statement"
)]
fn build_history_seed_statement() -> Statement {
    let spacing_secs =
        HISTORY_WINDOW.as_secs() / u64::try_from(HISTORY_SAMPLES).expect("the sample count fits");
    Statement::from_string(
        DbBackend::Postgres,
        format!(
            "WITH d AS (
                 SELECT id, architecture, row_number() OVER (ORDER BY id) - 1 AS k, count(*) OVER () AS total
                 FROM derivation WHERE architecture = '{ARM}')
             INSERT INTO derivation_metric
                 (id, derivation, pname, architecture, oom_killed, build_time_ms, peak_ram_mb, build_cores, worker_id, created_at)
             SELECT uuidv7(), d.id, 'group' || (n % {HISTORY_GROUPS}), d.architecture, false,
                    1000 + 100 * (n % 97), 256, 4, 'worker',
                    (now() AT TIME ZONE 'UTC') - make_interval(secs => n * {spacing_secs})
             FROM generate_series(0, {last}) n JOIN d ON d.k = n % d.total",
            last = HISTORY_SAMPLES - 1,
        ),
    )
}

async fn seed_busy_evaluations_with_build_history(case: &SchedulerCase) {
    for e in 0..BUSY_EVALUATIONS {
        case.seed(busy_evaluation(e)).await;
    }
    case.seed(evaluations_waiting_for_a_missing_feature()).await;
    case.db
        .connection()
        .execute_raw(build_history_seed_statement())
        .await
        .expect("the build history seeds");
}

async fn time_m5_pass_steps(s: &crate::Scheduler) {
    let first_load = Instant::now();
    s.scoring
        .refresh_build_history(&s.db.worker_db)
        .await
        .expect("history loads");
    println!(
        "THROUGHPUT m5 step build history first load ({HISTORY_SAMPLES} samples): {:.1}ms",
        ms(first_load.elapsed())
    );
    time_pass_steps(s, "m5 step").await;
    median_of("m5 step", "estimate all pending builds", || async {
        let pending = s
            .call(|reply| crate::actor::SchedulerMsg::EstimatesToRefresh {
                changes: crate::build_history::Changes::everything(),
                reply,
            })
            .await
            .expect("pending builds");
        let history = Arc::clone(&s.scoring.build_history);
        let estimates = tokio::task::spawn_blocking(move || history.estimate_all(pending))
            .await
            .expect("estimates");
        let _ = s
            .cast(crate::actor::SchedulerMsg::LearnEstimates { estimates })
            .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "measurement, run explicitly"]
async fn m5_dependency_hop_latency_through_the_dispatch_actor_with_busy_evaluations() {
    let case = SchedulerCase::start(chain_of_builds(shape(), EvaluationId::now_v7())).await;
    seed_busy_evaluations_with_build_history(&case).await;
    case.connect(BUSY_WORKER, w_all().arch(&[ARM]).slots(BUSY_WORKER_SLOTS))
        .await;
    case.admit_startable_moves().await;
    let mut building = 0;
    while let Some(assignment) = case.request_job(BUSY_WORKER, JobKind::Build).await {
        case.report_building(BUSY_WORKER, assignment.job_id()).await;
        building += 1;
    }
    let pending = case
        .scheduler
        .counts()
        .await
        .expect("scheduler counts")
        .pending;
    println!(
        "THROUGHPUT m5 seeded: {} busy + {WAITING_EVALUATIONS} waiting evaluations, {building} builds building, {pending} jobs pending, {HISTORY_SAMPLES} history samples in {HISTORY_GROUPS} groups",
        BUSY_EVALUATIONS
    );
    time_m5_pass_steps(&case.scheduler).await;

    case.connect(BUILD_WORKER, w_all().slots(1)).await;
    let keys = chain_keys(&case).await;
    {
        let build_kick = case.scheduler.build_kick.clone();
        case.ctx
            .memory
            .startable_set
            .on_move(move || build_kick.kick());
    }
    let dispatch_actor_tree = gradient_util::shutdown::Shutdown::new();
    dispatch_actor_tree
        .supervise_now(crate::loops::build_dispatch_child_spec(&case.scheduler))
        .await
        .expect("the dispatch actor starts");
    case.scheduler.build_kick.kick();

    let measured = measure_start(&case).await;
    let hops = walk_chain(&case, &keys, "m5").await;
    measure_end(&case, measured, "m5", hops).await;
    dispatch_actor_tree
        .cancel_and_drain(Duration::from_secs(10))
        .await;
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

#[tokio::test]
async fn enqueue_many_applies_member_held_and_dead_routes_and_signals_once() {
    use crate::cluster::Route;
    use gradient_entity::build::BuildStatus;
    use gradient_entity::ids::ClusterJobId;

    let case = SchedulerCase::start(ready_builds(shape(), EvaluationId::now_v7(), 4)).await;
    case.connect(BUILD_WORKER, w_all()).await;
    assert!(
        case.job_limit(BUILD_WORKER, JobKind::Build, 1)
            .await
            .is_empty()
    );
    let paths: Vec<String> = (0..4).map(|i| package_path('a', i)).collect();
    let mut shared_builds = Vec::new();
    let mut keys = Vec::new();
    for path in &paths {
        shared_builds.push(case.sb(path).await);
        keys.push(case.key(path).await);
    }
    let mut jobs: HashMap<String, crate::jobs::PendingComputeJob> =
        crate::loops::pending_build_jobs(&case.scheduler, shared_builds)
            .await
            .expect("the startable builds load")
            .into_iter()
            .collect();
    let cluster = ClusterJobId::now_v7();
    let routes = [
        Route::Single,
        Route::Member(Box::new(crate::cluster::book::book_tests::member_of(
            cluster, 2,
        ))),
        Route::Held,
        Route::Dead,
    ];
    let routed = routes
        .into_iter()
        .zip(&keys)
        .map(|(route, key)| {
            let job = jobs.remove(key).expect("every startable build loads");
            (route, key.clone(), crate::jobs::PendingJob::Compute(job))
        })
        .collect();
    let [single_key, member_key, held_key, _] = &keys[..] else {
        unreachable!()
    };
    let stats = case.scheduler.minute_stats;
    let before = super::count_of(
        stats,
        gradient_util::telemetry::metric::SCHEDULER_MESSAGE_MS,
        "EnqueueMany",
    );

    case.scheduler.enqueue_many_routed(routed).await.unwrap();

    assert_eq!(
        case.next_assignment(BUILD_WORKER).await.job_id(),
        single_key
    );
    let waiting = case
        .waiting_cluster(cluster)
        .await
        .expect("the member's cluster waits");
    let members: Vec<&str> = waiting.members.iter().map(|m| m.key.as_str()).collect();
    assert_eq!(members, [member_key.as_str()]);
    assert!(!case.pending(held_key).await);
    assert_eq!(case.sb(&paths[3]).await.status, BuildStatus::Aborted);
    assert_eq!(
        super::count_of(
            stats,
            gradient_util::telemetry::metric::SCHEDULER_MESSAGE_MS,
            "EnqueueMany"
        ),
        before + 1
    );
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

#[tokio::test]
async fn five_thousand_startable_builds_are_enqueued_in_chunks_each_after_its_ready_stamp() {
    use super::Recorded::{self, EnqueueMany, Ready};
    use super::{count_of, position, position_of_last_enqueue_many};
    use crate::actor::SchedulerMsg;
    use gradient_util::telemetry::metric;

    let case = SchedulerCase::start(ready_builds(shape(), EvaluationId::now_v7(), 5_000)).await;
    case.connect(BUILD_WORKER, w_all()).await;
    let stats = case.scheduler.minute_stats;
    let before = count_of(stats, metric::SCHEDULER_MESSAGE_MS, "EnqueueMany");

    let (events, kick) = case
        .admit_and_record_order(|scheduler| {
            let scheduler = scheduler.clone();
            let shutdown = scheduler.db.shutdown.clone();
            shutdown.spawn(async move { scheduler.cast(SchedulerMsg::ReOffer).await });
            Recorded::Message("ReOffer")
        })
        .await;

    let chunks: Vec<_> = events
        .iter()
        .filter(|e| !matches!(e, Recorded::Message(_)))
        .collect();
    assert_eq!(
        chunks,
        [
            &Ready(2000),
            &EnqueueMany(2000),
            &Ready(2000),
            &EnqueueMany(2000),
            &Ready(1000),
            &EnqueueMany(1000)
        ]
    );
    assert_eq!(
        count_of(stats, metric::SCHEDULER_MESSAGE_MS, "EnqueueMany"),
        before + 3
    );
    assert!(position(&events, &kick) < position_of_last_enqueue_many(&events));
    let all_stamped = async {
        while case
            .count(r#"SELECT count(*) FROM derivation_build WHERE status = 1 AND ready_at IS NULL"#)
            .await
            > 0
        {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), all_stamped)
        .await
        .expect("the graph writer stamps every queued build");
    case.finish().await;
}

fn extract_derivation_and_hash(assignment: &Assignment) -> (String, String) {
    let Job::Compute(build) = &assignment.job else {
        panic!("a build job, got {:?}", assignment.job);
    };
    let drv = build
        .build
        .drv_path
        .trim_start_matches("/nix/store/")
        .to_owned();
    let hash = build.build.outputs[0]
        .path
        .trim_start_matches("/nix/store/")
        .split_once('-')
        .map_or_else(String::new, |(hash, _)| hash.to_owned());
    (drv, hash)
}

#[tokio::test]
async fn a_slow_output_commit_of_one_build_does_not_delay_the_stage_of_another_on_the_same_worker()
{
    use gradient_entity::build::BuildStatus;
    use gradient_entity::dispatched_job::DispatchedJobOutcome;
    use gradient_util::telemetry::metric;
    use gradient_wire::types::BuildStage;
    use sea_orm::TransactionTrait;

    let case = SchedulerCase::start(ready_builds(shape(), EvaluationId::now_v7(), 4)).await;
    case.connect(BUILD_WORKER, w_all().slots(4)).await;
    case.admit_startable_moves().await;
    let mut assignments = Vec::new();
    for _ in 0..4 {
        assignments.push(
            case.request_job(BUILD_WORKER, JobKind::Build)
                .await
                .expect("the worker takes each of the four builds"),
        );
    }
    for assignment in &assignments {
        case.report_building(BUILD_WORKER, assignment.job_id())
            .await;
    }

    let output_pause = case
        .db
        .connection()
        .begin()
        .await
        .expect("start transaction to pause build output commit");
    output_pause
        .execute_unprepared("LOCK TABLE derivation_output IN SHARE MODE")
        .await
        .expect("derivation_output table has a lock");
    let enter_stage_before = super::count_of(
        case.scheduler.minute_stats,
        metric::SCHEDULER_MESSAGE_MS,
        "EnterStage",
    );
    let first_output_committed = AtomicBool::new(false);
    let first_output = async {
        case.report_build_output(
            BUILD_WORKER,
            assignments[0].job_id(),
            instant_outputs(&assignments[0]),
            false,
            None,
        )
        .await;
        first_output_committed.store(true, Ordering::SeqCst);
    };
    let second_stage_while_paused = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        tokio::time::timeout(
            Duration::from_secs(2),
            case.enter_stage(BUILD_WORKER, assignments[1].job_id(), BuildStage::Build),
        )
        .await
        .expect("the second build's Build stage applies while the first output commit is paused");
        let paused = !first_output_committed.load(Ordering::SeqCst);
        let enter_stage_during_pause = super::count_of(
            case.scheduler.minute_stats,
            metric::SCHEDULER_MESSAGE_MS,
            "EnterStage",
        );
        output_pause
            .rollback()
            .await
            .expect("derivation_output lock released");
        (paused, enter_stage_during_pause)
    };
    let ((), (paused, enter_stage_during_pause)) =
        tokio::join!(first_output, second_stage_while_paused);
    assert!(paused, "the first build output commit waited for the pause");
    assert!(
        enter_stage_during_pause > enter_stage_before,
        "the second build entered Build while the first build output commit was paused"
    );

    for assignment in &assignments[1..] {
        case.report_build_output(
            BUILD_WORKER,
            assignment.job_id(),
            instant_outputs(assignment),
            false,
            None,
        )
        .await;
    }
    for assignment in &assignments {
        let (drv, hash) = extract_derivation_and_hash(assignment);
        case.commit_nar(output_nar(&drv, &hash)).await;
        case.complete(
            BUILD_WORKER,
            assignment.job_id(),
            assignment.assignment_id(),
            Vec::new(),
            0,
        )
        .await;
        assert_eq!(case.sb(&drv).await.status, BuildStatus::Completed);
        let dispatches = case.assignments(assignment.job_id()).await;
        assert_eq!(dispatches.len(), 1);
        assert_eq!(dispatches[0].outcome, Some(DispatchedJobOutcome::Completed));
    }
    case.finish().await;
}

#[tokio::test]
async fn a_worker_that_lost_a_source_of_a_held_drv_still_builds() {
    use super::{A, A_OUT, B, B_OUT, S_OUT, failure, store_path};
    use gradient_entity::build::BuildStatus;
    use gradient_wire::types::{BuildFailureKind, BuildStage};
    use gradient_wire::worker_store_path_bloom_filter::decode_store_path_hash_into_two_u64_words;

    let evaluation = EvaluationId::now_v7();
    let source_path = store_path(S_OUT, "b-src");
    let seed = shape()
        .evaluation(evaluation)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(A)
        .inputs_recorded()
        .probed()
        .drv_cached()
        .entry_point(&attr_of(A))
        .job()
        .output(A_OUT)
        .depends_on(B)
        .build_status(BuildStatus::Queued)
        .derivation(B)
        .inputs_recorded()
        .probed()
        .drv_cached()
        .job()
        .output(B_OUT)
        .build_status(BuildStatus::Completed)
        .cached_output(B)
        .add_input_source_and_cache_path(&source_path);
    let case = SchedulerCase::start(seed).await;
    case.db
        .execute(&format!(
            "UPDATE cached_path SET file_hash = '{}'",
            gradient_storage::file_hash_sri(b"source-nar")
        ))
        .await;
    let stored_source = case.cached_path(S_OUT).await.expect("the source is cached");
    case.ctx
        .storage
        .nar_storage
        .put(
            &stored_source.nar_object_storage_key,
            b"source-nar".to_vec(),
        )
        .await
        .expect("the source NAR is stored");
    gradient_db::scheduling::dependency_graph_load::load_in_flight_evaluations(
        &case.ctx.worker_db,
        &case.ctx.memory.derivation_dependencies,
    )
    .await
    .expect("the dependency graph loads");

    case.connect(BUILD_WORKER, w_all()).await;
    let b_drv_hash = B.split_once('-').expect("store path hash").0;
    let b_drv_words =
        decode_store_path_hash_into_two_u64_words(b_drv_hash).expect("valid nix base32 hash");
    case.scheduler
        .enter_build_stage(BUILD_WORKER, "prior", BuildStage::Build, vec![b_drv_words])
        .await;
    case.wait_for_scheduler().await;

    case.admit_startable_moves().await;
    let first = case
        .request_job(BUILD_WORKER, JobKind::Build)
        .await
        .expect("first assignment");
    assert!(
        !first.input_closure_rows.iter().any(|row| row.hash == S_OUT),
        "held drv source should be skipped: {:?}",
        first.input_closure_rows
    );
    assert!(
        first.input_closure_rows.iter().any(|row| row.hash == B_OUT),
        "dependency output should still arrive: {:?}",
        first.input_closure_rows
    );

    let key = first.job_id().to_owned();
    case.report_building(BUILD_WORKER, &key).await;
    case.fail(
        BUILD_WORKER,
        &key,
        first.assignment_id(),
        failure(BuildFailureKind::InputsUnavailable)
            .error("missing source")
            .missing(&[source_path]),
    )
    .await;
    assert!(
        case.cached_path(S_OUT).await.is_some(),
        "present source remains cached"
    );
    assert_eq!(case.sb(A).await.status, BuildStatus::FailedTransient);

    case.install_worker_local_store_bloom_filter(BUILD_WORKER, &[])
        .await;
    case.backdate_shared_build(A, gradient_types::now() - chrono::Duration::seconds(60))
        .await;
    case.requeue_transient_retries().await;
    case.admit_startable_moves().await;

    let retry = case
        .request_job(BUILD_WORKER, JobKind::Build)
        .await
        .expect("retry assignment");
    assert!(
        retry.input_closure_rows.iter().any(|row| row.hash == S_OUT),
        "after refreshing filters, the source arrives in the closure: {:?}",
        retry.input_closure_rows
    );
    let retry_key = retry.job_id().to_owned();
    case.report_building(BUILD_WORKER, &retry_key).await;
    case.commit_nar(output_nar(A, A_OUT)).await;
    case.report_build_output(
        BUILD_WORKER,
        &retry_key,
        instant_outputs(&retry),
        false,
        None,
    )
    .await;
    case.complete(
        BUILD_WORKER,
        &retry_key,
        retry.assignment_id(),
        Vec::new(),
        0,
    )
    .await;
    assert_eq!(case.sb(A).await.status, BuildStatus::Completed);
    case.finish().await;
}
