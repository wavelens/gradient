/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap};
use std::future::{Future, poll_fn};
use std::ops::RangeInclusive;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::future::join_all;
use futures::stream::FuturesUnordered;
use gradient_db::connection::find_sessions_with_transaction_older_than;
use gradient_db::graph::can_start::{
    ParentWithPendingInputs, SWEEP_CHUNKS_PER_TRANSACTION, SWEEP_LOCK_CHUNK,
};
use gradient_db::graph::consistency::{
    BuildGraphConsistencyCheckStep, ConsistencyCheckRepairScopeChunkProgress,
};
use gradient_db::{DbContext, MissingRow};
use gradient_entity::StorePathError;
use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::AttemptOutcome;
use gradient_entity::entry_point::{License, Licenses};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{CacheId, DerivationBuildId, DerivationId, EvaluationId};
use gradient_entity::{derivation, derivation_build};
use gradient_fixtures::shape::{Shape, shape};
use gradient_fixtures::test_date;
use gradient_util::shutdown::Shutdown;
use gradient_wire::types::{self, DiscoveredDerivation};
use sea_orm::{
    ConnectionTrait, DatabaseTransaction, EntityTrait, IntoActiveModel, TransactionTrait,
};

use super::signing::add_waiting_build_that_depends_on_completed_build;
use super::two_writers::{answer, ask, pause_before_commit, until_paused};
use super::{
    A, A_OUT, B, B_OUT, C, C_OUT, Case, D, D_OUT, NOTE_TRANSACTIONS, SOURCE, Z, Z_OUT, batch,
    chain, drv, nar, reported_output, together, transactions_writing, walked_a_above_a_stub,
    with_attr, with_output, with_references,
};
use crate::messages::{
    BuildClaimResult, BuildCompleted, GcRequest, NarCommit, QueuedBuildOutput, RequeueScope,
    Transition,
};
use crate::test_ctx::{Batch, BatchReport};
use crate::writer::{
    CLAIM_TRANSACTION_KIND, DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS, GRAPH_TX_ATTEMPTS,
    GraphMsg, GraphWriterTransactionLimits, MAX_REPAIR_STEP_RETRIES, RECORD_ROW_BUDGET_OVERRIDE,
    REPAIR_STEP_FAIL_COUNT, postgres_sqlstate_from_error_chain,
};
use gradient_util::telemetry::metric::{
    GRAPH_SAVEPOINT_COUNT, GRAPH_TRANSACTION_MS, GRAPH_TRANSACTION_RETRIES,
};

const DERIVATION_UPDATE_TRANSACTION_ID_TRIGGER_SQL: &str = "
    CREATE TRIGGER record_top_level_transaction_id_on_unrecorded_input_closure_count_update
        AFTER UPDATE OF unrecorded_input_closure_count ON derivation
        FOR EACH ROW WHEN (OLD.unrecorded_input_closure_count <> NEW.unrecorded_input_closure_count)
        EXECUTE FUNCTION note_transaction('unrecorded_input_closure_count');
    CREATE TRIGGER note_wanted_change_transaction_id
        AFTER UPDATE OF wanted ON derivation_build
        FOR EACH ROW WHEN (OLD.wanted <> NEW.wanted)
        EXECUTE FUNCTION note_transaction('wanted');
    CREATE TRIGGER note_blocking_deps_change_transaction_id
        AFTER UPDATE OF blocking_deps ON derivation_build
        FOR EACH ROW WHEN (OLD.blocking_deps <> NEW.blocking_deps)
        EXECUTE FUNCTION note_transaction('blocking_deps');
";

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Injection {
    Returned,
    Swallowed,
}

pub(super) struct Injected<T> {
    pub(super) result: anyhow::Result<T>,
    pub(super) attempts: u32,
}

async fn poll_once_and_check_still_pending<T>(
    mut future: Pin<&mut impl Future<Output = T>>,
) -> bool {
    poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx).is_pending())).await
}

pub(super) async fn inject_error<T, F, Fut>(
    case: &Case,
    sqlstate: &str,
    injection: Injection,
    on_attempts: RangeInclusive<u32>,
    work: F,
) -> Injected<T>
where
    F: Fn(DbContext) -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    let raise =
        &format!("DO $$ BEGIN RAISE EXCEPTION 'injected' USING ERRCODE = '{sqlstate}'; END $$");
    let attempts = &AtomicU32::new(0);
    let (work, on_attempts) = (&work, &on_attempts);
    let result = case
        .run_in_transaction_with_limits(
            DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS,
            move |scoped| async move {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                let done = work(scoped.clone()).await?;
                if on_attempts.contains(&attempt) {
                    let raised = scoped.worker_db.execute_unprepared(raise).await;
                    if injection == Injection::Returned {
                        raised?;
                    }
                }

                Ok(done)
            },
        )
        .await;

    Injected {
        result,
        attempts: attempts.load(Ordering::SeqCst),
    }
}

async fn walk_with_error(
    case: &Case,
    evaluation: EvaluationId,
    derivation: DiscoveredDerivation,
    sqlstate: &str,
    on_attempts: RangeInclusive<u32>,
) -> Injected<BatchReport> {
    let batch = &case.tasked(evaluation, vec![derivation]).await;
    inject_error(
        case,
        sqlstate,
        Injection::Returned,
        on_attempts,
        |scoped| async move { Case::walk_in(&scoped, batch).await },
    )
    .await
}

async fn open_second_transaction_and_lock_derivation_build_row(
    case: &Case,
    path: &str,
) -> DatabaseTransaction {
    let derivation = case.db.id_of(path).await;
    let lock =
        format!("SELECT 1 FROM derivation_build WHERE derivation = '{derivation}' FOR UPDATE");
    let holder = case
        .ctx
        .worker_db
        .begin()
        .await
        .expect("open a second transaction");
    let locked = holder
        .execute_unprepared(&lock)
        .await
        .map(|done| done.rows_affected());
    assert_eq!(
        locked.as_ref().ok(),
        Some(&1),
        "one lock on one shared build row for {path}"
    );
    holder
}

pub(super) fn entry_point(path: &str, output: &str, attr: &str) -> DiscoveredDerivation {
    with_attr(with_output(drv(path, &[]), output), attr)
}

async fn distinct_top_level_transaction_ids_that_changed_counter_column(
    case: &Case,
    counter: &str,
) -> BTreeSet<String> {
    transactions_writing(case, counter)
        .await
        .into_iter()
        .collect()
}

async fn insert_many_created_shared_builds_with_wrong_blocking_deps(case: &Case, count: usize) {
    let connection = case.db.connection();
    let derivations: Vec<derivation::Model> = (0..count)
        .map(|i| derivation::Model {
            id: DerivationId::now_v7(),
            hash: format!("{i:032}"),
            name: "bulk".into(),
            architecture: "x86_64-linux".into(),
            inputs_recorded: true,
            created_at: test_date(),
            ..Default::default()
        })
        .collect();
    for chunk in derivations.chunks(SWEEP_LOCK_CHUNK) {
        let shared_builds = chunk.iter().map(|d| derivation_build::Model {
            id: DerivationBuildId::now_v7(),
            derivation: d.id,
            status: BuildStatus::Created,
            blocking_deps: 1,
            created_at: test_date(),
            updated_at: test_date(),
            ..Default::default()
        });
        derivation::Entity::insert_many(
            chunk
                .iter()
                .cloned()
                .map(IntoActiveModel::into_active_model),
        )
        .exec_without_returning(&connection)
        .await
        .expect("insert derivation");
        derivation_build::Entity::insert_many(
            shared_builds.map(IntoActiveModel::into_active_model),
        )
        .exec_without_returning(&connection)
        .await
        .expect("insert shared builds");
    }
}

#[tokio::test]
async fn m01_a_batch_for_an_unknown_evaluation_fails_only_itself_inside_a_shared_flush() {
    let (e1, unknown) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(shape().evaluation(e1)).await;
    let gv = case.gv(e1).await;
    let of_e1 = case.tasked(e1, vec![entry_point(A, A_OUT, "pkg.a")]).await;
    let of_nobody = Batch {
        derivations: vec![
            crate::messages::EvaluationBatchDerivation::test_batch_entry_from_discovered_derivation(
                entry_point(Z, Z_OUT, "pkg.z"),
            ),
        ],
        task: of_e1.task,
        ..batch(unknown)
    };

    let (first, second) = together(case.walk_result(of_e1), case.walk_result(of_nobody)).await;

    assert!(first.is_ok(), "after 1: first result ok: {first:?}");
    let error = second.expect_err("after 1: second result error");
    assert_eq!(
        error.downcast_ref::<MissingRow>(),
        Some(&MissingRow::Evaluation { id: unknown }),
        "after 1: second result: {error:#}"
    );
    let (a, z) = (case.find_derivation(A).await, case.find_derivation(Z).await);
    assert!(a.is_some(), "after 1: derivation(A) present");
    assert_eq!(z, None, "after 1: no derivation(Z)");
    assert!(case.gv(e1).await > gv, "after 1: gv(E1) rose");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn m02_a_bad_dependency_path_fails_only_its_batch_in_a_shared_flush() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(shape().evaluation(e1).evaluation(e2)).await;
    let (gv1, gv2) = (case.gv(e1).await, case.gv(e2).await);
    let above_bad = with_attr(with_output(drv(A, &["bad"]), A_OUT), "pkg.a");
    let of_e1 = case.tasked(e1, vec![above_bad]).await;
    let of_e2 = case.tasked(e2, vec![entry_point(C, C_OUT, "pkg.c")]).await;

    let (first, second) = together(case.walk_result(of_e1), case.walk_result(of_e2)).await;

    assert!(first.is_err(), "after 1: first result error: {first:?}");
    assert!(second.is_ok(), "after 1: second result ok: {second:?}");
    let (a, c) = (case.find_derivation(A).await, case.find_derivation(C).await);
    assert_eq!(a, None, "after 1: no derivation(A)");
    assert!(c.is_some(), "after 1: derivation(C) present");
    assert_eq!(case.gv(e1).await, gv1, "after 1: gv(E1) unchanged");
    assert_eq!(case.gv(e2).await, gv2 + 1, "after 1: gv(E2) +1");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn m03_a_malformed_nar_among_queued_commits_fails_alone_and_the_good_paths_are_committed() {
    let e1 = EvaluationId::now_v7();
    let seed = chain(e1).derivation(B).build_status(BuildStatus::Completed);
    let case = Case::start_with_unstored_outputs(seed, 1).await;
    let malformed = "/nix/store/zz-not-nix32-x";
    let of_b = with_references(nar(B_OUT, "b"), &[(B_OUT, "b")]);
    let of_malformed = NarCommit {
        store_path: malformed.into(),
        ..nar(SOURCE, "source")
    };
    let of_source = nar(SOURCE, "source");

    let mut results = None;
    let mut committed_kinds = Vec::new();
    let metrics = case
        .record_writer_metrics(async {
            committed_kinds = case
                .record_writer_order(async {
                    results = Some(
                        together(
                            case.commit_nar_result(of_b),
                            together(
                                case.commit_nar_result(of_malformed),
                                case.commit_nar_result(of_source),
                            ),
                        )
                        .await,
                    );
                })
                .await;
        })
        .await;
    let (first, (second, third)) = results.expect("the commits reply");

    assert!(
        savepoint_labels(&metrics).contains(&"commit_nar"),
        "the failed attempt runs again with savepoints: {metrics:?}"
    );
    assert_eq!(
        sample_count(&metrics, GRAPH_TRANSACTION_MS, "commit_nar"),
        committed_kinds
            .iter()
            .filter(|kind| **kind == "commit_nar")
            .count(),
        "one sample per committed transaction: {metrics:?}"
    );
    assert_eq!(
        sample_count(&metrics, GRAPH_TRANSACTION_RETRIES, "commit_nar"),
        0,
        "{metrics:?}"
    );
    assert!(first.is_ok(), "after 1: first result ok: {first:?}");
    assert!(third.is_ok(), "after 1: third result ok: {third:?}");
    let error = second.expect_err("after 1: second result error");
    assert_eq!(
        error.downcast_ref::<StorePathError>(),
        Some(&StorePathError::Malformed(malformed.into())),
        "after 1: second result: {error:#}"
    );
    let stored = case.find_cached_path(B_OUT).await;
    assert!(stored.is_some(), "after 1: cached_path(B_OUT) present");
    let stored = case.find_cached_path(SOURCE).await;
    assert!(stored.is_some(), "after 1: cached_path(SRC) present");
    assert!(case.sb(B).await.fetchable, "after 1: sb(B).fetchable");
    let status = case.sb(A).await.status;
    assert_eq!(status, BuildStatus::Queued, "after 1: sb(A).status");
    case.zero_drift("step 1").await;
    case.finish().await;
}

static CLUSTER_CLAIM_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn m04_cluster_claim_commits_without_record_group_before_nar_commit() {
    let _claims = CLUSTER_CLAIM_TEST_LOCK.lock().await;
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let walk = case.tasked(e1, vec![entry_point(A, A_OUT, "pkg.a")]).await;
    let commit = NarCommit {
        producer: case.make_worker_producer_for_evaluation_project(e1).await,
        ..with_references(nar(A_OUT, "a"), &[(A_OUT, "a")])
    };
    crate::testing::write_commit_compressed_object_to_object_storage(&case.ctx, &commit).await;
    let claim = crate::messages::ClusterClaim {
        cluster: gradient_entity::ids::ClusterJobId::now_v7(),
        attempt: gradient_entity::ids::ClusterAttemptId::now_v7(),
        now: gradient_types::now(),
        members: Vec::new(),
    };

    let order = case
        .record_writer_order(async {
            let ((walked, committed), claimed) = together(
                together(case.walk_result(walk), case.graph.commit_nar(commit)),
                case.graph.claim_cluster(claim),
            )
            .await;
            walked.expect("the batch is written");
            committed.expect("the NAR is committed");
            claimed.expect("the cluster claim is written");
        })
        .await;

    assert_eq!(order, ["claim_cluster", "record", "commit_nar"]);
    assert!(case.output_stored(A, "out").await, "cached_path(A) stored");
    case.zero_drift("after the cluster claim").await;
    case.finish().await;
}

#[tokio::test]
async fn m04_a_batch_and_a_commit_queued_together_see_each_other_after_the_flush() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    case.sql(NOTE_TRANSACTIONS).await;
    let walk = case.tasked(e1, vec![entry_point(A, A_OUT, "pkg.a")]).await;
    let commit = NarCommit {
        producer: case.make_worker_producer_for_evaluation_project(e1).await,
        ..with_references(nar(A_OUT, "a"), &[(A_OUT, "a")])
    };
    crate::testing::write_commit_compressed_object_to_object_storage(&case.ctx, &commit).await;

    let (walked, committed) = together(case.walk_result(walk), case.graph.commit_nar(commit)).await;

    walked.expect("after 1: the batch is written");
    committed.expect("after 1: the NAR is committed");
    let stored = case.output_stored(A, "out").await;
    assert!(stored, "after 1: cached_path(output(A,out).hash) stored");
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.missing_runtime_deps, a.fetchable),
        (BuildStatus::Created, 0, false),
        "after 1: sb(A)"
    );
    let of_walk = transactions_writing(&case, "derivation").await;
    let of_commit = transactions_writing(&case, "cached_path").await;
    let ([walk], [commit]) = (of_walk.as_slice(), of_commit.as_slice()) else {
        panic!(
            "after 1: {of_walk:?} {of_commit:?} come from one transaction for the batch and one for the commit."
        );
    };
    let transaction_order = |id: &String| id.parse::<u64>().expect("Transaction ID is a number");
    assert!(
        transaction_order(walk) < transaction_order(commit),
        "after 1: batch commit with a transaction older than the NAR: {walk} {commit}"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn m04_nar_commit_in_last_record_group_keeps_derivation_created() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let walk = case
        .tasked(
            e1,
            vec![
                entry_point(B, B_OUT, "pkg.b"),
                entry_point(A, A_OUT, "pkg.a"),
            ],
        )
        .await;
    let commit = NarCommit {
        producer: case.make_worker_producer_for_evaluation_project(e1).await,
        ..with_references(nar(A_OUT, "a"), &[(A_OUT, "a")])
    };
    crate::testing::write_commit_compressed_object_to_object_storage(&case.ctx, &commit).await;
    RECORD_ROW_BUDGET_OVERRIDE.set(Some(1));

    let order = case
        .record_writer_order(async {
            let (walked, committed) =
                together(case.walk_result(walk), case.graph.commit_nar(commit)).await;
            walked.expect("the batch is written");
            committed.expect("the NAR is committed");
        })
        .await;

    RECORD_ROW_BUDGET_OVERRIDE.set(None);
    assert_eq!(order, ["record", "record", "commit_nar"]);
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.missing_runtime_deps, a.fetchable),
        (BuildStatus::Created, 0, false),
        "sb(A)"
    );
    assert!(case.output_stored(A, "out").await, "cached_path(A) stored");
    case.zero_drift("after the commit").await;
    case.finish().await;
}

#[tokio::test]
async fn m05_a_transaction_past_its_budget_is_rolled_back_completely() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let gv = case.gv(e1).await;
    let walk = &case.tasked(e1, vec![entry_point(A, A_OUT, "pkg.a")]).await;

    let graph_writer_transaction_limits_with_50_ms_total_time_budget =
        GraphWriterTransactionLimits {
            transaction_wall_clock_time_limit: Duration::from_millis(50),
            ..DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS
        };
    let slow = case
        .run_in_transaction_with_limits(
            graph_writer_transaction_limits_with_50_ms_total_time_budget,
            |scoped| async move {
                Case::walk_in(&scoped, walk).await?;
                tokio::time::sleep(Duration::from_millis(500)).await;
                Ok(())
            },
        )
        .await;

    let error = slow.expect_err("after 1: the transaction is past its budget");
    assert!(
        error.to_string().contains("graph transaction exceeded"),
        "after 1: {error:#}"
    );
    assert!(
        crate::writer::derivation_save_failure_user_message(&error)
            .contains("database transaction ran longer than the"),
        "after 1: user message for {error:#}"
    );
    let derivations = case.db.rows::<derivation::Entity>().await;
    assert!(derivations.is_empty(), "after 1: no derivation");
    assert_eq!(case.gv(e1).await, gv, "after 1: gv(E1) unchanged");
    case.zero_drift("step 1").await;

    case.walk(walk.clone()).await;

    let a = case.find_derivation(A).await;
    assert!(a.is_some(), "after 2: derivation(A) present");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn m06_a_deadlock_or_serialization_error_retries_the_transaction_a_unique_violation_not() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let gv = case.gv(e1).await;

    let a = entry_point(A, A_OUT, "pkg.a");
    let deadlock = walk_with_error(&case, e1, a, "40P01", 1..=1).await;

    deadlock.result.expect("after 1: ok");
    assert_eq!(deadlock.attempts, 2, "after 1: the second attempt commits");
    let a = case.find_derivation(A).await;
    assert!(a.is_some(), "after 1: derivation(A) present");
    assert_eq!(case.gv(e1).await, gv + 1, "after 1: gv(E1) +1 exactly");
    case.zero_drift("step 1").await;

    let c = entry_point(C, C_OUT, "pkg.c");
    let serialization = walk_with_error(&case, e1, c, "40001", 1..=GRAPH_TX_ATTEMPTS).await;

    assert!(serialization.result.is_err(), "after 2: error");
    assert_eq!(
        serialization.attempts, GRAPH_TX_ATTEMPTS,
        "after 2: error once every attempt failed"
    );
    let c = case.find_derivation(C).await;
    assert_eq!(c, None, "after 2: no derivation(C)");
    case.zero_drift("step 2").await;

    let d = entry_point(D, D_OUT, "pkg.d");
    let unique = walk_with_error(&case, e1, d, "23505", 1..=1).await;

    assert!(unique.result.is_err(), "after 3: error");
    assert_eq!(unique.attempts, 1, "after 3: error after 1 attempt");
    let d = case.find_derivation(D).await;
    assert_eq!(d, None, "after 3: no derivation(D)");
    case.zero_drift("step 3").await;
    case.finish().await;
}

#[tokio::test]
async fn m07_a_transaction_aborted_by_a_swallowed_error_is_rolled_back_not_committed() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1)).await;
    let shared_build = &case.sb(B).await;

    let swallowed = inject_error(
        &case,
        "22P02",
        Injection::Swallowed,
        1..=GRAPH_TX_ATTEMPTS,
        |scoped| async move {
            Ok(gradient_db::status::update_derivation_build_status(
                &scoped,
                shared_build.clone(),
                BuildStatus::Building,
            )
            .await?)
        },
    )
    .await;

    let error = swallowed.result.expect_err("after 1: result error");
    assert!(
        error.to_string().contains("aborted before commit"),
        "after 1: {error:#}"
    );
    assert_eq!(
        swallowed.attempts, GRAPH_TX_ATTEMPTS,
        "after 1: every attempt is aborted"
    );
    let status = case.sb(B).await.status;
    assert_eq!(status, BuildStatus::Queued, "after 1: sb(B).status");
    let attempts = case.attempts(B).await;
    assert!(
        attempts.is_empty(),
        "after 1: no attempt of B: {attempts:?}"
    );
    assert_eq!(
        case.counters(e1).await,
        [2, 2, 0, 1, 0],
        "after 1: counters(E1)"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

const FAIL_WANTED_WRITE_TRIGGER_SQL: &str = "
    CREATE FUNCTION fail_wanted_write() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN RAISE EXCEPTION 'injected' USING ERRCODE = '22P02'; END $$;
    CREATE TRIGGER fail_wanted_write
        BEFORE UPDATE OF wanted ON derivation_build
        FOR EACH ROW WHEN (OLD.wanted <> NEW.wanted)
        EXECUTE FUNCTION fail_wanted_write();
";

#[tokio::test]
async fn a_walk_error_inside_the_writer_transaction_fails_it_once_with_its_own_code() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1)).await;
    let a = case.db.id_of(A).await;
    let set_wanted_of_b = |wanted: bool| {
        format!(
            "UPDATE derivation_build SET wanted = {wanted} WHERE derivation IN \
             (SELECT id FROM derivation WHERE hash = '{}')",
            &B[..32]
        )
    };
    case.sql(&set_wanted_of_b(false)).await;
    case.sql(FAIL_WANTED_WRITE_TRIGGER_SQL).await;
    let attempts = &AtomicU32::new(0);

    let result = case
        .run_in_transaction_with_limits(
            DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS,
            move |scoped| async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                gradient_db::graph::can_start::update_and_settle_need(&scoped.worker_db, &[a])
                    .await?;
                Ok(())
            },
        )
        .await;

    let error = result.expect_err("the walk cannot write wanted");
    assert_eq!(
        postgres_sqlstate_from_error_chain(&error).as_deref(),
        Some("22P02"),
        "the walk error reaches the writer, not a later statement: {error:#}"
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 1, "no retry");
    assert!(!case.sb(B).await.wanted, "sb(B).wanted stays false");
    case.sql("DROP TRIGGER fail_wanted_write ON derivation_build")
        .await;
    case.sql(&set_wanted_of_b(true)).await;
    case.finish().await;
}

#[tokio::test]
async fn m08_a_commit_outside_the_transaction_of_the_writer_is_refused() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1)).await;
    let commit = with_references(nar(B_OUT, "b"), &[(B_OUT, "b")]);

    let refused = case.commit_nar_outside_tx(commit).await;

    assert!(refused.is_err(), "after 1: error: {refused:?}");
    let stored = case.find_cached_path(B_OUT).await;
    assert_eq!(stored, None, "after 1: no cached_path(B_OUT)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn m09_an_entry_point_keeps_the_licenses_of_its_attribute() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let licensed = DiscoveredDerivation {
        licenses: vec![types::License::Spdx { id: "MIT".into() }],
        ..entry_point(A, A_OUT, "pkg.a")
    };

    case.walk(case.tasked(e1, vec![licensed]).await).await;

    let points = case.entry_points(e1).await;
    assert_eq!(
        points.iter().map(|p| &p.licenses).collect::<Vec<_>>(),
        vec![&Licenses(vec![License::Spdx { id: "MIT".into() }])],
        "after 1: licenses of pkg.a"
    );
    case.finish().await;
}

#[tokio::test]
async fn m09b_two_derivations_with_one_attribute_in_a_batch_leave_one_entry_point_on_the_first_without_exec()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;

    case.walk(
        case.tasked(
            e1,
            vec![
                entry_point(A, A_OUT, "pkg.a"),
                entry_point(B, B_OUT, "pkg.a"),
            ],
        )
        .await,
    )
    .await;

    let points = case.entry_points(e1).await;
    let columns: Vec<_> = points
        .iter()
        .map(|p| {
            (
                p.eval.as_str(),
                p.derivation,
                p.exec.clone(),
                p.repo_check_id,
                p.dep_counts_version,
                p.dep_counts_computed_at,
                p.licenses.clone(),
            )
        })
        .collect();
    let expected = vec![(
        "pkg.a",
        case.db.id_of(A).await,
        None,
        None,
        None,
        None,
        Licenses(vec![]),
    )];
    assert_eq!(columns, expected, "after 1: entry points of E1");
    case.finish().await;
}

#[tokio::test]
async fn m10_two_batches_of_one_evaluation_queued_together_are_written_in_one_pass() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let gv = case.gv(e1).await;
    let of_a = case.tasked(e1, vec![entry_point(A, A_OUT, "pkg.a")]).await;
    let of_c = case.tasked(e1, vec![entry_point(C, C_OUT, "pkg.c")]).await;

    let (first, second) = together(case.walk_result(of_a), case.walk_result(of_c)).await;

    let first = first.expect("after 1: first result ok");
    let second = second.expect("after 1: second result ok");
    assert_eq!(first.walked, 2, "after 1: first report covers the group");
    assert_eq!(second.walked, 2, "after 1: second report covers the group");
    let (a, c) = (case.find_derivation(A).await, case.find_derivation(C).await);
    assert!(a.is_some(), "after 1: derivation(A) present");
    assert!(c.is_some(), "after 1: derivation(C) present");
    assert_eq!(case.gv(e1).await, gv + 1, "after 1: gv(E1) +1");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn m11_a_bad_batch_fails_the_whole_group_of_its_evaluation_and_every_reply() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(shape().evaluation(e1).evaluation(e2)).await;
    let (gv1, gv2) = (case.gv(e1).await, case.gv(e2).await);
    let above_bad = with_attr(with_output(drv(C, &["bad"]), C_OUT), "pkg.c");
    let of_e1_good = case.tasked(e1, vec![entry_point(A, A_OUT, "pkg.a")]).await;
    let of_e1_bad = case.tasked(e1, vec![above_bad]).await;
    let of_e2 = case.tasked(e2, vec![entry_point(B, B_OUT, "pkg.b")]).await;

    let (good, bad, other) = tokio::join!(
        case.walk_result(of_e1_good),
        case.walk_result(of_e1_bad),
        case.walk_result(of_e2)
    );

    assert!(good.is_err(), "after 1: good batch of E1 error: {good:?}");
    assert!(bad.is_err(), "after 1: bad batch of E1 error: {bad:?}");
    assert!(other.is_ok(), "after 1: batch of E2 ok: {other:?}");
    let (a, b) = (case.find_derivation(A).await, case.find_derivation(B).await);
    assert_eq!(a, None, "after 1: no derivation(A)");
    assert!(b.is_some(), "after 1: derivation(B) present");
    assert_eq!(case.gv(e1).await, gv1, "after 1: gv(E1) unchanged");
    assert_eq!(case.gv(e2).await, gv2 + 1, "after 1: gv(E2) +1");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn m12_graph_writer_retries_row_lock_then_fails_when_lock_never_released() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(walked_a_above_a_stub(e1)).await;
    let gv = case.gv(e1).await;
    let walk_of_b = &case.tasked(e1, vec![with_output(drv(B, &[]), B_OUT)]).await;
    let graph_writer_transaction_limits_with_50ms_lock_wait_timeout =
        GraphWriterTransactionLimits {
            statement_lock_wait_timeout: Duration::from_millis(50),
            ..DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS
        };

    let derivation_b_build_row_lock_transaction =
        open_second_transaction_and_lock_derivation_build_row(&case, B).await;
    let attempts = &AtomicU32::new(0);
    let never_released = case
        .run_in_transaction_with_limits(
            graph_writer_transaction_limits_with_50ms_lock_wait_timeout,
            |scoped| async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                Case::walk_in(&scoped, walk_of_b).await
            },
        )
        .await;

    let error = never_released.expect_err("after 1: error");
    assert_eq!(
        postgres_sqlstate_from_error_chain(&error).as_deref(),
        Some("55P03"),
        "after 1: root cause is a lock timeout: {error:#}"
    );
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        GRAPH_TX_ATTEMPTS,
        "after 1: error once every attempt failed"
    );
    let b = case.derivation(B).await;
    assert!(!b.inputs_recorded, "after 1: derivation(B) is still a stub");
    assert_eq!(case.gv(e1).await, gv, "after 1: gv(E1) unchanged");
    derivation_b_build_row_lock_transaction
        .rollback()
        .await
        .expect("second transaction releases that lock");
    case.zero_drift("step 1").await;

    let derivation_b_build_row_lock_transaction = &Mutex::new(Some(
        open_second_transaction_and_lock_derivation_build_row(&case, B).await,
    ));
    let attempts = &AtomicU32::new(0);
    let released = case
        .run_in_transaction_with_limits(
            graph_writer_transaction_limits_with_50ms_lock_wait_timeout,
            |scoped| async move {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                if attempt == 3 {
                    let holder = derivation_b_build_row_lock_transaction
                        .lock()
                        .expect("holder mutex poisoned")
                        .take();
                    if let Some(holder) = holder {
                        holder.rollback().await?;
                    }
                }
                Case::walk_in(&scoped, walk_of_b).await
            },
        )
        .await;

    released.expect("after 2: ok");
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        3,
        "after 2: commit on the third attempt"
    );
    let b = case.derivation(B).await;
    assert!(b.inputs_recorded, "after 2: derivation(B) walked");
    assert_eq!(case.gv(e1).await, gv + 1, "after 2: gv(E1) +1 exactly");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn m13_old_holder_transaction_is_returned_and_recent_transaction_is_not() {
    let case = Case::start(shape()).await;
    let transaction_age_threshold = Duration::from_secs(1);

    let transaction_open_longer_than_age_threshold =
        open_transaction_and_set_application_name(&case, "holder").await;
    tokio::time::sleep(transaction_age_threshold * 3).await;
    let young_open_transaction = open_transaction_and_set_application_name(&case, "young").await;
    let postgres_session_rows_with_old_transactions =
        find_sessions_with_transaction_older_than(&case.ctx.worker_db, transaction_age_threshold)
            .await
            .expect("after 1: the session query runs");

    let holder = postgres_session_rows_with_old_transactions
        .iter()
        .find(|session| session.application_name.as_deref() == Some("holder"))
        .expect("after 1: the holder transaction is listed");
    assert!(
        holder.current_transaction_age_milliseconds >= 1000,
        "after 1: holder age {}",
        holder.current_transaction_age_milliseconds
    );
    assert_eq!(
        holder.state.as_deref(),
        Some("idle in transaction"),
        "after 1: holder state"
    );
    assert!(
        postgres_session_rows_with_old_transactions
            .iter()
            .all(|session| session.application_name.as_deref() != Some("young")),
        "after 1: the young transaction is not listed"
    );
    young_open_transaction
        .rollback()
        .await
        .expect("young transaction rolls back");
    transaction_open_longer_than_age_threshold
        .rollback()
        .await
        .expect("holder transaction rolls back");
    case.finish().await;
}

async fn open_transaction_and_set_application_name(
    case: &Case,
    application_name: &str,
) -> DatabaseTransaction {
    let transaction = case
        .ctx
        .worker_db
        .begin()
        .await
        .expect("open a transaction");
    transaction
        .execute_unprepared(&format!("SET application_name = '{application_name}'"))
        .await
        .expect("set the application name");
    transaction
}

#[tokio::test]
async fn m14_two_check_steps_repair_counters_and_a_large_scope_in_several_transactions() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1)).await;
    let (a, b) = (case.db.id_of(A).await, case.db.id_of(B).await);
    case.sql(&format!(
        "UPDATE derivation SET unrecorded_input_closure_count = 3 WHERE id = '{a}'"
    ))
    .await;
    case.sql(&format!(
        "UPDATE derivation_build SET wanted = false WHERE derivation = '{b}'"
    ))
    .await;
    case.sql(NOTE_TRANSACTIONS).await;
    case.sql(DERIVATION_UPDATE_TRANSACTION_ID_TRIGGER_SQL).await;

    let report = case
        .graph
        .run_consistency_checks()
        .await
        .expect("after 1: run consistency check");

    assert_eq!(
        (report.walk_drift, report.need_drift),
        (1, 1),
        "after 1: {report:?}"
    );
    let closure_count_changed_tx_ids =
        distinct_top_level_transaction_ids_that_changed_counter_column(
            &case,
            "unrecorded_input_closure_count",
        )
        .await;
    let wanted =
        distinct_top_level_transaction_ids_that_changed_counter_column(&case, "wanted").await;
    assert_eq!(
        closure_count_changed_tx_ids.len(),
        1,
        "after 1: repaired 1 transaction unrecorded_input_closure_count"
    );
    assert_eq!(wanted.len(), 1, "after 1: wanted = 1 repaired transaction");
    assert!(
        closure_count_changed_tx_ids.is_disjoint(&wanted),
        "after 1: one commit per step, each in its own transaction"
    );
    case.zero_drift("step 1").await;

    let bulk = SWEEP_LOCK_CHUNK * SWEEP_CHUNKS_PER_TRANSACTION + 1;
    insert_many_created_shared_builds_with_wrong_blocking_deps(&case, bulk).await;

    let report = case
        .graph
        .run_consistency_checks()
        .await
        .expect("after 2: consistency check executed");

    assert!(
        report.counter_drift >= bulk as i64,
        "after 2: all drifted counters reported: {report:?}"
    );
    let blocking_deps =
        distinct_top_level_transaction_ids_that_changed_counter_column(&case, "blocking_deps")
            .await;
    assert!(
        blocking_deps.len() > 1,
        "after 2: repair the scope across multiple transactions: {blocking_deps:?}"
    );
    let drifted = case
        .db
        .texts(
            "SELECT count(*)::text FROM derivation_build db JOIN derivation d ON d.id = db.derivation \
             WHERE d.name = 'bulk' AND db.blocking_deps <> 0",
        )
        .await;
    assert_eq!(
        drifted,
        ["0"],
        "after 2: recount of blocking_deps for each inserted shared build"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

const BUILD_JOB_WRITTEN_IN_TRIGGER_SQL: &str = "
    CREATE TRIGGER note_build_job AFTER INSERT ON build_job
        FOR EACH ROW EXECUTE FUNCTION note_transaction();
";

async fn delete_build_job_rows_for_derivation_store_paths(case: &Case, paths: &[&str]) {
    for path in paths {
        let derivation = case.db.id_of(path).await;
        case.sql(&format!(
            "DELETE FROM build_job WHERE derivation = '{derivation}'"
        ))
        .await;
    }
}

async fn derivation_ids_with_build_jobs_for_evaluation(
    case: &Case,
    evaluation: EvaluationId,
) -> BTreeSet<DerivationId> {
    case.jobs(evaluation)
        .await
        .into_iter()
        .map(|job| job.derivation)
        .collect()
}

#[tokio::test]
async fn consistency_check_adopts_orphaned_subtrees_under_live_evaluation_leaves_parentless_open_build_and_window_size_one_scan_matches_unbounded_scan()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .probed()
            .drv_cached()
            .output(A_OUT)
            .depends_on(B)
            .depends_on(D)
            .derivation(B)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .depends_on(C)
            .derivation(C)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(C_OUT)
            .build_status(BuildStatus::Queued)
            .derivation(D)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(D_OUT)
            .build_status(BuildStatus::Queued)
            .derivation(Z)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .output(Z_OUT)
            .build_status(BuildStatus::Skipped),
    )
    .await;
    delete_build_job_rows_for_derivation_store_paths(&case, &[B, C]).await;

    let report = case.drift().await;

    assert_eq!(report.adopted, 2, "After 1: {report:?}");
    assert!(
        case.job(e1, B).await.is_some() && case.job(e1, C).await.is_some(),
        "after 1: build jobs for B and C now belong to evaluation e1"
    );
    let z = case.db.id_of(Z).await;
    assert_eq!(
        case.db
            .texts(&format!(
                "SELECT count(*)::text FROM build_job WHERE derivation = '{z}'"
            ))
            .await,
        ["0"],
        "after 1: Z has no parent, so no names apply to it"
    );
    assert_eq!(
        case.sb(Z).await.status,
        BuildStatus::Skipped,
        "after 1: Z stays Skipped"
    );
    let report = case.drift().await;
    assert_eq!(
        report.total(),
        0,
        "after 1 run: second check found nothing to repair: {report:?}"
    );

    case.sql(NOTE_TRANSACTIONS).await;
    case.sql(BUILD_JOB_WRITTEN_IN_TRIGGER_SQL).await;
    delete_build_job_rows_for_derivation_store_paths(&case, &[B, C, D]).await;

    let one_open_build_per_transaction_consistency_check_report = case
        .graph
        .run_consistency_checks_scanning_open_builds_per_transaction(1)
        .await
        .expect("after 2: run a check per transaction to scan one open build");

    let transactions: BTreeSet<String> = transactions_writing(&case, "build_job")
        .await
        .into_iter()
        .collect();
    assert_eq!(
        transactions.len(),
        2,
        "after 2: two transactions name the subtrees under B and under D: {transactions:?}"
    );
    let derivation_ids_named_after_one_build_per_transaction_run =
        derivation_ids_with_build_jobs_for_evaluation(&case, e1).await;
    case.sql("DELETE FROM written_in").await;
    delete_build_job_rows_for_derivation_store_paths(&case, &[B, C, D]).await;

    let default_window_consistency_check_report = case
        .graph
        .run_consistency_checks()
        .await
        .expect("after 3: run the check with the default window");

    let transactions: BTreeSet<String> = transactions_writing(&case, "build_job")
        .await
        .into_iter()
        .collect();
    assert_eq!(
        transactions.len(),
        1,
        "after 3: one window can identify all builds in one transaction: {transactions:?}"
    );
    assert_eq!(
        (
            one_open_build_per_transaction_consistency_check_report.adopted,
            derivation_ids_named_after_one_build_per_transaction_run,
        ),
        (
            default_window_consistency_check_report.adopted,
            derivation_ids_with_build_jobs_for_evaluation(&case, e1).await,
        ),
        "after 3 rounds: both window sizes adopt the same pair"
    );
    assert_eq!(
        default_window_consistency_check_report.adopted, 3,
        "after 3 rounds: both window sizes adopt the same pair"
    );
    case.finish().await;
}

#[tokio::test]
async fn row_lock_timeout_in_first_step_still_repairs_wanted_counter_of_other_build() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1)).await;
    let (a, b) = (case.db.id_of(A).await, case.db.id_of(B).await);
    case.sql(&format!(
        "UPDATE derivation SET unrecorded_input_closure_count = 3 WHERE id = '{a}'"
    ))
    .await;
    case.sql(&format!(
        "UPDATE derivation_build SET wanted = false WHERE derivation = '{b}'"
    ))
    .await;
    let holder = case
        .ctx
        .worker_db
        .begin()
        .await
        .expect("open a second transaction");
    let locked = holder
        .execute_unprepared(&format!(
            "SELECT 1 FROM derivation WHERE id = '{a}' FOR UPDATE"
        ))
        .await
        .map(|done| done.rows_affected());
    assert_eq!(
        locked.as_ref().ok(),
        Some(&1),
        "One lock on the derivation row for A"
    );

    let report = case
        .graph
        .run_consistency_checks()
        .await
        .expect("After 1: skip the locked step and end the check");

    assert_eq!(
        (report.walk_drift, report.need_drift),
        (0, 1),
        "after 1: {report:?}"
    );
    holder
        .rollback()
        .await
        .expect("second transaction releases that lock");

    let report = case
        .graph
        .run_consistency_checks()
        .await
        .expect("after 2: run consistency check");

    assert_eq!(
        (report.walk_drift, report.need_drift),
        (1, 0),
        "after 2: {report:?}"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn m15_two_batches_of_different_evaluations_committed_in_separate_transactions_let_the_first_reply_and_rows_be_visible_while_a_lock_holds_only_the_second()
 {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(walked_a_above_a_stub(e2).evaluation(e1)).await;
    case.sql(NOTE_TRANSACTIONS).await;
    let of_e1 = case.tasked(e1, vec![entry_point(C, C_OUT, "pkg.c")]).await;
    let of_e2 = case.tasked(e2, vec![entry_point(D, D_OUT, "pkg.d")]).await;

    let (first, second) = together(case.walk_result(of_e1), case.walk_result(of_e2)).await;

    first.expect("after 1: first result ok");
    second.expect("after 1: second result ok");
    let transactions: BTreeSet<String> = transactions_writing(&case, "derivation")
        .await
        .into_iter()
        .collect();
    assert_eq!(
        transactions.len(),
        2,
        "after 1: commit the E1 batch and the E2 batch in two separate transactions: {transactions:?}"
    );
    case.zero_drift("step 1").await;

    let derivation_b_build_row_lock_transaction =
        open_second_transaction_and_lock_derivation_build_row(&case, B).await;
    let of_e1 = case.tasked(e1, vec![entry_point(Z, Z_OUT, "pkg.z")]).await;
    let of_e2 = case.tasked(e2, vec![with_output(drv(B, &[]), B_OUT)]).await;
    let mut second = Box::pin(case.walk_result(of_e2));

    let (first, second_sent) = together(
        tokio::time::timeout(
            DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS.statement_lock_wait_timeout / 2,
            case.walk_result(of_e1),
        ),
        poll_once_and_check_still_pending(second.as_mut()),
    )
    .await;

    first
        .expect("after 2: E1 responded. E2 waited for the lock.")
        .expect("after 2: the first result is OK");
    assert!(
        second_sent,
        "after 2: E2 batch went out and no reply came back yet"
    );
    let z = case.find_derivation(Z).await;
    assert!(z.is_some(), "After 2: derivation(Z) is present");
    let waiting = poll_once_and_check_still_pending(second.as_mut()).await;
    assert!(waiting, "After 2: batches from E2 wait for the lock");
    let b = case.derivation(B).await;
    assert!(!b.inputs_recorded, "after 2: derivation(B) is still a stub");
    derivation_b_build_row_lock_transaction
        .rollback()
        .await
        .expect("second transaction releases that lock");

    second.await.expect("After 3: second result is OK");
    let b = case.derivation(B).await;
    assert!(b.inputs_recorded, "After 3: derivation(B) walked");
    case.zero_drift("step 3").await;
    case.finish().await;
}

gradient_db::sql! {
    READ_PLAN_CACHE_MODE_AND_BACKEND_PROCESS_ID = "SELECT current_setting('plan_cache_mode') AS plan_cache_mode, pg_backend_pid() AS backend_process_id",
        params = [];
}

async fn read_plan_cache_mode_and_backend_process_id<C: ConnectionTrait>(db: &C) -> (String, i32) {
    let row = db
        .query_one_raw(READ_PLAN_CACHE_MODE_AND_BACKEND_PROCESS_ID.stmt())
        .await
        .expect("read the plan cache mode")
        .expect("the settings row is present");
    (
        row.try_get("", "plan_cache_mode").unwrap(),
        row.try_get("", "backend_process_id").unwrap(),
    )
}

#[tokio::test]
async fn m16_writer_transaction_forces_generic_plans_and_its_connection_returns_to_the_pool_without_it()
 {
    let case = Case::start(shape()).await;

    let (inside, writer_backend_process_id) = case
        .run_in_transaction_with_limits(
            DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS,
            |scoped| async move {
                Ok(read_plan_cache_mode_and_backend_process_id(&scoped.worker_db).await)
            },
        )
        .await
        .expect("the writer transaction commits");
    let mut after_commit_on_writer_connection = None;
    for _ in 0..64 {
        let (mode, backend_process_id) =
            read_plan_cache_mode_and_backend_process_id(&case.ctx.worker_db).await;
        if backend_process_id == writer_backend_process_id {
            after_commit_on_writer_connection = Some(mode);
            break;
        }
    }

    assert_eq!(inside, "force_generic_plan");
    assert_eq!(after_commit_on_writer_connection.as_deref(), Some("auto"));
    case.finish().await;
}

#[tokio::test]
async fn call_while_graph_writer_is_down_reaches_restarted_graph_writer() {
    let mut case = Case::start(shape().evaluation(EvaluationId::now_v7())).await;
    case.writer
        .kill_and_wait(None)
        .await
        .expect("The test killed the graph writer.");
    let graph_writer_restart_task = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        case.graph
            .spawn(case.ctx.clone(), None, None)
            .await
            .expect("Restart the graph writer.")
    };
    let (writer, ()) = tokio::join!(graph_writer_restart_task, async {
        case.graph
            .upstream_probed(Vec::new())
            .await
            .expect("Calls made during a restart reach the restarted graph writer.");
    });

    case.writer = writer;
    case.finish().await;
}

#[tokio::test]
async fn test_failed_signing_transaction_still_commits_demotion_of_completed_build_with_missing_stored_output_and_writes_no_signature()
 {
    let (case, c1) =
        start_case_with_completed_dependency_without_stored_output_and_completed_dependency_with_stored_output()
            .await;

    let (parent_builds, _) =
        crate::claims::read_page_of_parent_builds_with_dependency_outputs_to_publish(
            &case.ctx.worker_db,
            DerivationId::nil(),
            DerivationId::new(uuid::Uuid::max()),
            crate::claims::INITIAL_PARENT_BUILD_PAGE_ROWS,
            gradient_db::caches::demotion::MAX_PUBLISHED_PARENT_BUILDS_PER_SIGNING_PASS,
        )
        .await
        .expect("Read the parent build page");
    let signed_dependency_output_rows =
        crate::claims::select_and_sign_dependency_outputs_of_parent_build_page(
            &case.ctx,
            &parent_builds,
        )
        .await
        .expect("Select dependency outputs and sign them.");
    let failed_signing = inject_error(&case, "23505", Injection::Returned, 1..=1, |scoped| {
        let signed_dependency_output_rows = signed_dependency_output_rows.clone();
        async move {
            crate::transition::apply(
                &scoped,
                Transition::SignStoredInputsIntoReadWriteBinaryCache {
                    signed_dependency_output_rows_to_insert: signed_dependency_output_rows,
                },
            )
            .await
        }
    })
    .await;
    assert!(
        failed_signing.result.is_err(),
        "The signing pass returned the injected error after 1."
    );

    case.graph
        .run_consistency_checks()
        .await
        .expect("the consistency check is written");

    assert_ne!(
        case.sb(B).await.status,
        BuildStatus::Completed,
        "After 2: the consistency check demoted build B. The demotion persisted in the committed state."
    );
    assert!(
        !case
            .signatures(D_OUT)
            .await
            .iter()
            .any(|row| row.cache == c1 && row.signature.is_some()),
        "after 2: the failed signing pass left no signature of D_OUT in the cache"
    );
    case.finish_with_drift().await;
}

async fn start_case_with_completed_dependency_without_stored_output_and_completed_dependency_with_stored_output()
-> (Case, CacheId) {
    let (stored_build_outputs_owner_evaluation_id, e1) =
        (EvaluationId::now_v7(), EvaluationId::now_v7());
    let c1 = CacheId::now_v7();
    let seed = shape()
        .evaluation(stored_build_outputs_owner_evaluation_id)
        .cached_path(D_OUT, "d")
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .into_cache(c1)
        .keyed(Case::key());
    let seed = add_waiting_build_that_depends_on_completed_build(
        seed,
        (A, A_OUT),
        (B, B_OUT),
        BuildStatus::Created,
    );
    let seed = add_waiting_build_that_depends_on_completed_build(
        seed,
        (C, C_OUT),
        (D, D_OUT),
        BuildStatus::Queued,
    );
    (Case::start_with_unstored_outputs(seed, 1).await, c1)
}

#[tokio::test]
async fn test_first_recount_postgres_lock_timeout_still_commits_demotion_of_completed_build_without_stored_output_copy()
 {
    let (case, _) =
        start_case_with_completed_dependency_without_stored_output_and_completed_dependency_with_stored_output()
            .await;
    let c = case.db.id_of(C).await;
    case.sql(&format!(
        "UPDATE derivation SET unrecorded_input_closure_count = 3 WHERE id = '{c}'"
    ))
    .await;
    let holder = case
        .ctx
        .worker_db
        .begin()
        .await
        .expect("A second transaction can open.");
    let locked = holder
        .execute_unprepared(&format!(
            "SELECT 1 FROM derivation WHERE id = '{c}' FOR UPDATE"
        ))
        .await
        .map(|done| done.rows_affected());
    assert_eq!(
        locked.as_ref().ok(),
        Some(&1),
        "One lock on the derivation row of C"
    );

    let report = case
        .graph
        .run_consistency_checks()
        .await
        .expect("Consistency checks skip locked steps and exit after 1.");

    assert_eq!(
        report.walk_drift, 0,
        "after 1: the locked recount of C found no walk drift"
    );
    assert_ne!(
        case.sb(B).await.status,
        BuildStatus::Completed,
        "After 1: B's demotion went through even though the first recheck hit a lock timeout"
    );
    holder
        .rollback()
        .await
        .expect("The second transaction can release the lock.");
    case.finish_with_drift().await;
}

#[tokio::test]
async fn test_completed_build_demotion_postgres_lock_timeout_still_repairs_walk_counter_and_demotes_after_lock_release()
 {
    let (case, _) =
        start_case_with_completed_dependency_without_stored_output_and_completed_dependency_with_stored_output()
            .await;
    let (b, c) = (case.db.id_of(B).await, case.db.id_of(C).await);
    case.sql(&format!(
        "UPDATE derivation SET unrecorded_input_closure_count = 3 WHERE id = '{c}'"
    ))
    .await;
    let holder = case
        .ctx
        .worker_db
        .begin()
        .await
        .expect("A second transaction can open.");
    let locked = holder
        .execute_unprepared(&format!(
            "SELECT 1 FROM derivation_build WHERE derivation = '{b}' FOR UPDATE"
        ))
        .await
        .map(|done| done.rows_affected());
    assert_eq!(
        locked.as_ref().ok(),
        Some(&1),
        "One lock on the derivation_build row for B."
    );

    let report = case
        .graph
        .run_consistency_checks()
        .await
        .expect("after 1: demotion reached the lock timeout. The consistency check steps still ran to the end.");

    assert_eq!(
        report.walk_drift, 1,
        "The consistency check step repaired C's walk counter after 1."
    );
    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::Completed,
        "B is still Completed after step 1. A lock is on the `derivation_build` row of B."
    );
    holder
        .rollback()
        .await
        .expect("The second transaction can release the lock.");

    case.graph
        .run_consistency_checks()
        .await
        .expect("After 2: consistency check");

    assert_ne!(
        case.sb(B).await.status,
        BuildStatus::Completed,
        "After 2: the next round demoted B."
    );
    case.finish_with_drift().await;
}

#[tokio::test]
async fn test_completed_build_demotion_non_lock_database_error_returns_round_report_with_walk_drift_one()
 {
    let (case, _) =
        start_case_with_completed_dependency_without_stored_output_and_completed_dependency_with_stored_output()
            .await;
    let (b, c) = (case.db.id_of(B).await, case.db.id_of(C).await);
    case.sql(&format!(
        "UPDATE derivation SET unrecorded_input_closure_count = 3 WHERE id = '{c}'; \
         CREATE FUNCTION reject_derivation_build_status_change_for_build_b() \
         RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
           RAISE EXCEPTION 'injected'; \
         END $$; \
         CREATE TRIGGER reject_build_b_status_change_before_derivation_build_update \
           BEFORE UPDATE ON derivation_build FOR EACH ROW \
           WHEN (OLD.derivation = '{b}' AND OLD.status IS DISTINCT FROM NEW.status) \
           EXECUTE FUNCTION reject_derivation_build_status_change_for_build_b();"
    ))
    .await;

    let error =
        case.graph.run_consistency_checks().await.expect_err(
            "After 1: the consistency check returned the error from the failed demotion.",
        );

    assert_eq!(
        error
            .downcast_ref::<crate::ConsistencyCheckErrors>()
            .map(|failed| failed.report.walk_drift),
        Some(1),
        "After 1: demotion failed with an error other than a lock timeout. The consistency check still repaired C's walk counter and returned the demotion error with the report."
    );
    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::Completed,
        "After 1: the demotion failed. B remains Completed."
    );
    case.sql(
        "DROP TRIGGER reject_build_b_status_change_before_derivation_build_update ON derivation_build",
    )
    .await;
    case.finish_with_drift().await;
}

#[tokio::test]
async fn test_failed_consistency_check_step_does_not_stop_later_steps() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1)).await;
    let c = case.db.id_of(B).await;
    case.sql(&format!(
        "UPDATE derivation SET unrecorded_input_closure_count = 3 WHERE id = '{c}'; \
         UPDATE evaluation SET active_shared_builds = active_shared_builds + 5 WHERE id = '{e1}'; \
         CREATE FUNCTION reject_derivation_update() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
           RAISE EXCEPTION 'injected'; END $$; \
         CREATE TRIGGER reject_derivation_update BEFORE UPDATE ON derivation \
           FOR EACH ROW EXECUTE FUNCTION reject_derivation_update();"
    ))
    .await;

    let error = case
        .graph
        .run_consistency_checks()
        .await
        .expect_err("the recount of the walk counter failed");

    let failed = error
        .downcast_ref::<crate::ConsistencyCheckErrors>()
        .expect("the error lists the failed steps");
    assert!(
        error
            .to_string()
            .contains("recount_unrecorded_input_closure_counts"),
        "{error:#}"
    );
    assert_eq!(failed.report.walk_drift, 0);
    assert_eq!(
        failed.report.eval_counter_drift, 1,
        "the last step repaired the counter of the evaluation"
    );
    case.sql("DROP TRIGGER reject_derivation_update ON derivation")
        .await;
    case.finish_with_drift().await;
}

#[tokio::test]
async fn test_consistency_check_after_timeout_continues_at_same_step() {
    let case = Case::start(chain(EvaluationId::now_v7())).await;
    let c = case.db.id_of(B).await;
    case.sql(&format!(
        "UPDATE derivation SET unrecorded_input_closure_count = 3 WHERE id = '{c}'"
    ))
    .await;
    let mut progress = ConsistencyCheckRepairScopeChunkProgress::default();
    progress.current_step = BuildGraphConsistencyCheckStep::ReadRepairScope;
    *case.graph.timed_out_check_progress.lock() = Some(progress);

    let continued = case.graph.run_consistency_checks().await.unwrap();
    let from_first_step = case.graph.run_consistency_checks().await.unwrap();

    assert_eq!(continued.walk_drift, 0, "the earlier step was not repeated");
    assert_eq!(from_first_step.walk_drift, 1);
    case.finish_with_drift().await;
}

#[tokio::test]
async fn test_recheck_of_pending_runtime_dependencies_empties_queue() {
    let case = Case::start(chain(EvaluationId::now_v7())).await;
    case.sql(
        "INSERT INTO store_path_pending_runtime_dependency_recheck (hash) \
         SELECT 'hash' || n FROM generate_series(1, 2001) n",
    )
    .await;

    case.graph
        .recheck_pending_runtime_dependencies()
        .await
        .unwrap();

    assert_eq!(
        case.count("SELECT count(*) FROM store_path_pending_runtime_dependency_recheck")
            .await,
        0
    );
    case.finish().await;
}

async fn test_case_with_finished_walk(evaluation: EvaluationId) -> Case {
    let case = Case::start(shape().evaluation(evaluation).only_evaluate()).await;
    case.walk(
        case.tasked(evaluation, vec![with_attr(drv(A, &[]), "pkg.a")])
            .await,
    )
    .await;
    let _ = tokio::time::timeout(
        Duration::from_millis(10),
        case.ctx.wake.run_signature_sweep_now.notified(),
    )
    .await;
    case
}

fn build_evaluation_stream_completed_transition(evaluation: EvaluationId) -> Transition {
    Transition::EvalStreamCompleted { evaluation }
}

#[tokio::test]
async fn finishing_evaluation_wakes_signature_sweep_after_commit_within_one_second() {
    let e1 = EvaluationId::now_v7();
    let case = test_case_with_finished_walk(e1).await;
    let sweep = Arc::clone(&case.ctx.wake.run_signature_sweep_now);
    let connection = case.db.connection();
    let woken = Shutdown::new().spawn(async move {
        sweep.notified().await;
        let woken_at = Instant::now();
        let evaluation = gradient_entity::evaluation::Entity::find_by_id(e1)
            .one(&connection)
            .await
            .expect("The evaluation row is readable.")
            .expect("The evaluation is present.");
        (woken_at, evaluation.status)
    });

    case.transition(build_evaluation_stream_completed_transition(e1))
        .await;
    let returned_at = Instant::now();

    let (woken_at, status_when_woken) = tokio::time::timeout(Duration::from_secs(1), woken)
        .await
        .expect("The signature sweep got a wake-up within 1 second after the transition returned.")
        .expect("Task waiting for wake exited.");
    match woken_at.checked_duration_since(returned_at) {
        Some(delay) => println!(
            "The wake for the signature sweep arrived {delay:?} after the transition returned."
        ),
        None => println!(
            "The wake for the signature sweep arrived {:?} before the transition returned.",
            returned_at.duration_since(woken_at)
        ),
    }
    assert_eq!(
        status_when_woken,
        EvaluationStatus::Completed,
        "The second connection read the evaluation as Completed after the wake arrived."
    );
    case.finish().await;
}

#[tokio::test]
async fn failed_commit_of_finished_evaluation_sends_no_signature_sweep_wake() {
    let e1 = EvaluationId::now_v7();
    let case = test_case_with_finished_walk(e1).await;
    case.sql(
        "CREATE FUNCTION fail_commit_when_evaluation_is_finished() \
         RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
           RAISE EXCEPTION 'injected'; \
         END $$; \
         CREATE CONSTRAINT TRIGGER fail_commit_when_evaluation_is_finished \
           AFTER UPDATE ON evaluation DEFERRABLE INITIALLY DEFERRED FOR EACH ROW \
           WHEN (OLD.finished_at IS NULL AND NEW.finished_at IS NOT NULL) \
           EXECUTE FUNCTION fail_commit_when_evaluation_is_finished();",
    )
    .await;

    case.graph
        .transition(build_evaluation_stream_completed_transition(e1))
        .await
        .expect_err("The transaction to end the evaluation failed to commit.");

    assert!(
        tokio::time::timeout(
            Duration::from_millis(200),
            case.ctx.wake.run_signature_sweep_now.notified(),
        )
        .await
        .is_err(),
        "A transaction that failed to commit did not start the signature sweep."
    );
    assert_ne!(
        case.evaluation_status(e1).await,
        EvaluationStatus::Completed,
        "Evaluation isn't Completed after a failed commit."
    );
    case.sql("DROP TRIGGER fail_commit_when_evaluation_is_finished ON evaluation")
        .await;
    case.finish().await;
}

#[tokio::test]
async fn test_evaluation_batch_and_hits_queued_in_mailbox_after_maintenance_messages_get_replies_before_gc_and_consistency_check()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let of_e1 = case.tasked(e1, vec![entry_point(A, A_OUT, "pkg.a")]).await;
    let (requeued, requeue_reply) = tokio::sync::oneshot::channel();
    let (collected, gc_reply) = tokio::sync::oneshot::channel();
    let (checked, check_reply) = tokio::sync::oneshot::channel();
    let (recorded, record_reply) = tokio::sync::oneshot::channel();
    let (hit, hits_reply) = tokio::sync::oneshot::channel();

    for msg in [
        GraphMsg::Requeue(RequeueScope::TransientRetries, requeued.into()),
        GraphMsg::Gc(
            GcRequest::OrphanObjects {
                object_storage_keys: Vec::new(),
            },
            collected.into(),
        ),
        GraphMsg::Transition(
            Transition::RunConsistencyCheckStep {
                step: BuildGraphConsistencyCheckStep::CountAlarms,
                progress: ConsistencyCheckRepairScopeChunkProgress::default(),
            },
            checked.into(),
        ),
        GraphMsg::Record(of_e1, recorded.into()),
        GraphMsg::UpstreamHits(HashMap::new(), hit.into()),
    ] {
        case.writer
            .send_message(msg)
            .expect("the graph writer takes the message");
    }

    let replies: FuturesUnordered<Pin<Box<dyn Future<Output = &str>>>> = FuturesUnordered::new();
    replies.push(Box::pin(async {
        requeue_reply.await.map(|_| "requeue").unwrap()
    }));
    replies.push(Box::pin(async { gc_reply.await.map(|_| "gc").unwrap() }));
    replies.push(Box::pin(async {
        check_reply.await.map(|_| "check").unwrap()
    }));
    replies.push(Box::pin(async {
        record_reply.await.map(|_| "record").unwrap()
    }));
    replies.push(Box::pin(async {
        hits_reply.await.map(|_| "hits").unwrap()
    }));
    let order: Vec<&str> = replies.collect().await;

    let position = |label: &str| order.iter().position(|seen| *seen == label).unwrap();
    assert!(
        ["gc", "check"]
            .iter()
            .all(|gated| position(gated) > position("record").max(position("hits"))),
        "The record and hits replies need to arrive before the gc and check replies. The actual order was {order:?}."
    );
    case.finish().await;
}

async fn chain_with_created_dependency(evaluation: EvaluationId) -> Case {
    let case = Case::start(chain(evaluation)).await;
    case.override_sb(B, |build| {
        build.status = BuildStatus::Created;
        build.wanted = true;
    })
    .await;
    case
}

#[tokio::test]
async fn a_failed_stream_end_repair_step_is_queued_again_and_the_repair_finishes() {
    let e1 = EvaluationId::now_v7();
    let case = chain_with_created_dependency(e1).await;
    REPAIR_STEP_FAIL_COUNT.set(1);

    let order = case
        .record_writer_order(case.transition(build_evaluation_stream_completed_transition(e1)))
        .await;

    assert!(
        !order.contains(&"transition"),
        "the retried step needs no fallback: {order:?}"
    );
    assert_eq!(case.status(B).await, BuildStatus::Queued, "sb(B).status");
    assert_eq!(
        case.evaluation_status(e1).await,
        EvaluationStatus::Building,
        "evaluation(E1).status"
    );
    case.zero_drift("the retried repair").await;
    case.finish().await;
}

#[tokio::test]
async fn a_stream_end_repair_step_failing_past_its_retries_falls_back_to_one_repair_transaction() {
    let e1 = EvaluationId::now_v7();
    let case = chain_with_created_dependency(e1).await;
    REPAIR_STEP_FAIL_COUNT.set(MAX_REPAIR_STEP_RETRIES + 1);

    let order = case
        .record_writer_order(case.transition(build_evaluation_stream_completed_transition(e1)))
        .await;

    assert_eq!(order, ["transition"], "only the fallback repair commits");
    assert_eq!(case.status(B).await, BuildStatus::Queued, "sb(B).status");
    assert_eq!(
        case.evaluation_status(e1).await,
        EvaluationStatus::Building,
        "evaluation(E1).status"
    );
    case.zero_drift("the fallback repair").await;
    case.finish().await;
}

#[tokio::test]
async fn queued_repair_and_fallback_leave_shared_build_aborted() {
    assert_queued_transition_leaves_build_aborted(|evaluation, _| {
        build_evaluation_stream_completed_transition(evaluation)
    })
    .await;
}

#[tokio::test]
async fn queued_build_restart_and_fallback_leave_shared_build_aborted() {
    assert_queued_transition_leaves_build_aborted(|evaluation, derivation| {
        Transition::BuildRequestDerivationsSaved {
            evaluation,
            requested: vec![derivation],
        }
    })
    .await;
}

async fn assert_queued_transition_leaves_build_aborted(
    transition: impl Fn(EvaluationId, DerivationId) -> Transition,
) {
    for failed_steps in [0, MAX_REPAIR_STEP_RETRIES + 1] {
        let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let case = Case::start(
            chain(e1)
                .evaluation(e2)
                .evaluation_status(EvaluationStatus::EvaluatingDerivation)
                .derivation(B)
                .job(),
        )
        .await;
        let b = case.sb(B).await;
        let release = pause_before_commit("need_recheck");
        case.writer
            .send_message(GraphMsg::RecheckNeed(vec![b.derivation]))
            .expect("the graph writer takes the message");
        until_paused().await;

        REPAIR_STEP_FAIL_COUNT.set(failed_steps);
        let queued = ask(&case, |reply| {
            GraphMsg::Transition(transition(e2, b.derivation), reply)
        });
        case.abort_evaluation_without_message(e2).await;
        let aborted = ask(&case, |reply| {
            let abort = Transition::AbortBuild {
                evaluation: e1,
                shared_build: b.id,
            };
            GraphMsg::Transition(abort, reply)
        });
        release.notify_one();

        let report = answer(aborted, "the abort of B").await;
        assert_eq!(report.aborted_shared_builds, [b.id]);
        answer(queued, "the queued transition of E2").await;
        assert_eq!(
            case.status(B).await,
            BuildStatus::Aborted,
            "sb(B).status after {failed_steps} failed steps"
        );
        case.finish().await;
    }
}

#[tokio::test]
async fn repair_aborted_between_steps_does_not_queue_unstarted_build() {
    let e1 = EvaluationId::now_v7();
    let case = chain_with_created_dependency(e1).await;
    let release = pause_before_commit("repair_build_graph_chunk");

    together(
        case.transition(build_evaluation_stream_completed_transition(e1)),
        async {
            until_paused().await;
            case.abort_evaluation_without_message(e1).await;
            release.notify_one();
        },
    )
    .await;

    assert_eq!(case.status(B).await, BuildStatus::Created, "sb(B).status");
    case.transition(Transition::AbortEvaluationSharedBuilds {
        evaluation: e1,
        hard: true,
    })
    .await;
    case.finish().await;
}

const BUILD_ATTEMPT_WRITE_TRANSACTION_TRIGGER_SQL: &str = "
    CREATE TRIGGER note_build_attempt AFTER UPDATE ON build_attempt
        FOR EACH ROW EXECUTE FUNCTION note_transaction();
";

pub(super) fn building_with_open_dispatch(shape: Shape, path: &str, output: &str) -> Shape {
    shape
        .derivation(path)
        .inputs_recorded()
        .job()
        .probed()
        .drv_cached()
        .output(output)
        .build_status(BuildStatus::Building)
        .attempt(AttemptOutcome::Running, None)
        .open_assignment()
}

pub(super) const TEST_PARENT_DERIVATIONS_WAITING: usize = 600;

pub(super) fn parent_drv_path(index: usize) -> String {
    format!("q{index:031}-p{index}.drv")
}

pub(super) fn add_parent_derivations(shape: Shape, dependency_derivation: &str) -> Shape {
    (0..TEST_PARENT_DERIVATIONS_WAITING).fold(shape, |shape, index| {
        shape
            .derivation(&parent_drv_path(index))
            .inputs_recorded()
            .entry_point(&format!("pkg.p{index}"))
            .job()
            .probed()
            .drv_cached()
            .output(&format!("r{index:031}"))
            .depends_on(dependency_derivation)
    })
}

pub(super) fn parents_waiting_on_building_d(evaluation: EvaluationId) -> Shape {
    add_parent_derivations(
        building_with_open_dispatch(shape().evaluation(evaluation), D, D_OUT),
        D,
    )
}

pub(super) async fn parent_derivation_ids(case: &Case) -> BTreeSet<DerivationId> {
    case.db
        .texts("SELECT id::text FROM derivation WHERE hash LIKE 'q%'")
        .await
        .iter()
        .map(|id| DerivationId::new(id.parse().expect("a derivation id")))
        .collect()
}

pub(super) async fn count_queued_parent_builds(case: &Case) -> i64 {
    case.count(&format!(
        "SELECT count(*) FROM derivation_build b JOIN derivation d ON d.id = b.derivation \
         WHERE d.hash LIKE 'q%' AND b.status = {} AND b.blocking_deps = 0",
        gradient_db::sql::status::build(BuildStatus::Queued),
    ))
    .await
}

pub(super) async fn wait_for_unblocked_parents(case: &Case) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while case
            .count(
                "SELECT count(*) FROM derivation_build WHERE last_unblocked_parent_id IS NOT NULL",
            )
            .await
            > 0
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the graph writer unblocks every parent");
    case.flush().await;
}

#[tokio::test]
async fn w_another_message_runs_between_two_steps() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(parents_waiting_on_building_d(e1)).await;
    case.built_outputs(D, vec![reported_output(D_OUT, "d")], false)
        .await;
    let d = case.db.id_of(D).await;
    let release = pause_before_commit("unblock_parents");

    let kinds = case
        .record_writer_order(async {
            case.commit_nar(with_references(nar(D_OUT, "d"), &[(D_OUT, "d")]))
                .await;
            until_paused().await;
            case.writer
                .send_message(GraphMsg::RecheckNeed(vec![d]))
                .expect("the graph writer takes the message");
            release.notify_one();
            wait_for_unblocked_parents(&case).await;
        })
        .await;

    let kinds: Vec<&str> = kinds
        .into_iter()
        .filter(|kind| ["unblock_parents", "need_recheck"].contains(kind))
        .collect();
    assert_eq!(
        kinds,
        ["unblock_parents", "need_recheck", "unblock_parents"]
    );
    assert_eq!(
        count_queued_parent_builds(&case).await,
        TEST_PARENT_DERIVATIONS_WAITING as i64
    );
    case.finish().await;
}

#[tokio::test]
async fn w_a_flip_in_a_record_group_over_the_limit_is_continued_by_the_graph_writer() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        add_parent_derivations(shape().evaluation(e1), D)
            .derivation(D)
            .output(D_OUT)
            .cached_output(D),
    )
    .await;
    let d = case.db.id_of(D).await;
    case.sql(&format!(
        "DELETE FROM derivation_build WHERE derivation = '{d}'"
    ))
    .await;
    assert_eq!(count_queued_parent_builds(&case).await, 0, "after the seed");
    assert_eq!(
        case.drift().await.counter_drift,
        0,
        "the parents still count D after its build row is removed"
    );

    case.walk(case.tasked(e1, vec![with_output(drv(D, &[]), D_OUT)]).await)
        .await;
    wait_for_unblocked_parents(&case).await;

    assert!(case.sb(D).await.fetchable, "sb(D) is fetchable");
    assert_eq!(
        count_queued_parent_builds(&case).await,
        TEST_PARENT_DERIVATIONS_WAITING as i64
    );
    case.finish().await;
}

#[tokio::test]
async fn an_output_report_returns_the_parent_waiting_only_on_it() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        chain(e1)
            .derivation(B)
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Running, None)
            .open_assignment(),
    )
    .await;
    let (a, a_build, b) = (
        case.db.id_of(A).await,
        case.sb(A).await.id,
        case.db.id_of(B).await,
    );

    let reply = case
        .graph
        .queue_build_output(QueuedBuildOutput {
            shared_build: case.sb(B).await.id,
            dispatched_job: case.open_assignment(B).await.expect("a dispatch").id,
            outputs: vec![reported_output(B_OUT, "b")],
            metrics: None,
            substituted: false,
            used_compile_cache: false,
            other_derivations_on_worker: Vec::new(),
        })
        .await
        .expect("the build output report is written");

    assert_eq!(
        reply.parent_builds_ready_to_assign,
        vec![ParentWithPendingInputs {
            derivation: a,
            derivation_build: a_build,
            pending_inputs: vec![b],
        }]
    );
    case.finish().await;
}

#[tokio::test]
async fn a_result_built_with_the_compile_cache_is_marked_and_stays_out_of_the_metric_history() {
    let case = Case::start(building_with_open_dispatch(
        shape()
            .evaluation(EvaluationId::now_v7())
            .evaluation_status(EvaluationStatus::Building),
        B,
        B_OUT,
    ))
    .await;
    let report = |used_compile_cache, queued: QueuedBuildOutput| QueuedBuildOutput {
        metrics: Some(gradient_wire::types::BuildMetrics {
            build_time_ms: Some(1_000),
            peak_ram_mb: Some(100),
            ..Default::default()
        }),
        used_compile_cache,
        ..queued
    };

    for (used_compile_cache, expected_history_rows) in [(true, 0), (false, 1)] {
        let queued = output_report(&case, B, B_OUT, "b").await;
        case.graph
            .queue_build_output(report(used_compile_cache, queued))
            .await
            .expect("the build output report is written");

        assert_eq!(case.sb(B).await.used_compile_cache, used_compile_cache);
        assert_eq!(
            case.db
                .rows::<gradient_entity::derivation_metric::Entity>()
                .await
                .len(),
            expected_history_rows,
            "used_compile_cache: {used_compile_cache}"
        );
    }
    case.finish().await;
}

#[tokio::test]
async fn m13_an_output_report_after_the_commit_completes_in_its_own_batch() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(building_with_open_dispatch(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building),
        B,
        B_OUT,
    ))
    .await;

    case.commit_nar(nar(B_OUT, "b")).await;
    assert_eq!(
        case.status(B).await,
        BuildStatus::Building,
        "after the commit"
    );

    case.built_outputs(B, vec![reported_output(B_OUT, "b")], false)
        .await;

    assert_eq!(
        case.status(B).await,
        BuildStatus::Completed,
        "after the report"
    );
    let attempts = case.db.attempts(B).await;
    assert!(
        attempts.iter().all(|a| a.outputs_reported_at.is_some()),
        "{attempts:?}"
    );
    case.finish().await;
}

#[tokio::test]
async fn m14_a_thousand_output_reports_commit_in_batches() {
    let e1 = EvaluationId::now_v7();
    let builds: Vec<(String, String)> = (0..1000)
        .map(|i| (format!("{i:032}-n{i}.drv"), format!("v{i:031}")))
        .collect();
    let seeded = builds.iter().fold(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building),
        |shape, (path, output)| {
            building_with_open_dispatch(shape, path, output).cached_output(path)
        },
    );
    let case = Case::start(seeded).await;
    let mut reports = Vec::with_capacity(builds.len());
    for (path, output) in &builds {
        let package = path
            .trim_end_matches(".drv")
            .split_once('-')
            .expect("a name")
            .1;
        reports.push(QueuedBuildOutput {
            shared_build: case.sb(path).await.id,
            dispatched_job: case.db.open_assignment(path).await.expect("a dispatch").id,
            outputs: vec![reported_output(output, package)],
            metrics: None,
            substituted: false,
            used_compile_cache: false,
            other_derivations_on_worker: Vec::new(),
        });
    }
    case.sql(NOTE_TRANSACTIONS).await;
    case.sql(BUILD_ATTEMPT_WRITE_TRANSACTION_TRIGGER_SQL).await;

    let replies = join_all(
        reports
            .into_iter()
            .map(|report| case.graph.queue_build_output(report)),
    )
    .await;

    assert!(replies.iter().all(Result::is_ok), "every report is written");
    let transactions: BTreeSet<String> = transactions_writing(&case, "build_attempt")
        .await
        .into_iter()
        .collect();
    assert!(
        transactions.len() <= 20,
        "{} transactions",
        transactions.len()
    );
    assert_eq!(
        case.count("SELECT count(*) FROM derivation_build WHERE status = 3")
            .await,
        1000
    );
    case.finish().await;
}

#[tokio::test]
async fn m15_an_output_report_of_a_closed_dispatch_is_ignored() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        building_with_open_dispatch(
            shape()
                .evaluation(e1)
                .evaluation_status(EvaluationStatus::Building),
            B,
            B_OUT,
        )
        .cached_output(B),
    )
    .await;
    let dispatched_job = case.db.open_assignment(B).await.expect("a dispatch").id;
    case.close_assignment(B).await;

    case.send_build_output_for_build_path_naming_dispatched_job_id(
        B,
        dispatched_job,
        vec![reported_output(B_OUT, "b")],
        false,
    )
    .await;

    assert_eq!(case.status(B).await, BuildStatus::Building);
    let attempts = case.db.attempts(B).await;
    assert!(
        attempts.iter().all(|a| a.outputs_reported_at.is_none()),
        "{attempts:?}"
    );
    case.finish().await;
}

fn queued_build(shape: Shape, path: &str, output: &str) -> Shape {
    shape
        .derivation(path)
        .inputs_recorded()
        .entry_point(path)
        .job()
        .probed()
        .drv_cached()
        .output(output)
        .build_status(BuildStatus::Queued)
}

#[tokio::test]
async fn m_claims_queued_in_one_mailbox_turn_commit_in_one_transaction_before_their_replies() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(queued_build(queued_build(chain(e1), C, C_OUT), D, D_OUT)).await;
    let mut connections = Vec::new();
    let mut claims = Vec::new();
    for (worker, path) in [("w1", B), ("w2", C), ("w3", D)] {
        connections.push(case.db.ensure_open_worker_connection_id(worker).await);
        claims.push(vec![case.make_build_claim(e1, path, None).await]);
    }
    case.sql(NOTE_TRANSACTIONS).await;
    let (third, second, first) = (claims.pop(), claims.pop(), claims.pop());
    let claim_and_read_dispatch = |worker, connection, claims, path| {
        let case = &case;
        async move {
            let result = case
                .graph
                .claim_build_batch(worker, connection, claims)
                .await;
            (result, case.open_assignment(path).await)
        }
    };

    let (first, second, third) = tokio::join!(
        claim_and_read_dispatch("w1", connections[0], first.expect("claims of w1"), B),
        claim_and_read_dispatch("w2", connections[1], second.expect("claims of w2"), C),
        claim_and_read_dispatch("w3", connections[2], third.expect("claims of w3"), D),
    );

    for (worker, path, (result, assignment_at_reply)) in
        [("w1", B, first), ("w2", C, second), ("w3", D, third)]
    {
        let results = result.expect("the claim batch is written").results;
        assert_eq!(results, [BuildClaimResult::Claimed], "claims of {worker}");
        let assignment = assignment_at_reply.expect("the dispatch is committed at the reply");
        assert_eq!(assignment.worker_id, worker, "worker of {path}");
    }
    let transactions: BTreeSet<String> = transactions_writing(&case, "dispatched_job")
        .await
        .into_iter()
        .collect();
    assert_eq!(transactions.len(), 1, "transactions writing dispatched_job");
    case.zero_drift("after the flush").await;
    case.finish().await;
}

#[tokio::test]
async fn failing_claim_batch_keeps_output_reports() {
    let e1 = EvaluationId::now_v7();
    let building = building_with_open_dispatch(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building),
        B,
        B_OUT,
    )
    .cached_output(B);
    let case = Case::start(queued_build(
        queued_build(queued_build(building, C, C_OUT), D, D_OUT),
        Z,
        Z_OUT,
    ))
    .await;
    let open_of_b = case.open_assignment(B).await.expect("a dispatch");
    let report = QueuedBuildOutput {
        shared_build: case.sb(B).await.id,
        dispatched_job: open_of_b.id,
        outputs: vec![reported_output(B_OUT, "b")],
        metrics: None,
        substituted: false,
        used_compile_cache: false,
        other_derivations_on_worker: Vec::new(),
    };
    let first_good = case.make_build_claim(e1, C, None).await;
    let mut failing = case.make_build_claim(e1, D, None).await;
    failing.dispatch_row.id = open_of_b.id;
    let second_good = case.make_build_claim(e1, Z, None).await;
    let (w1, w2, w3) = (
        case.db.ensure_open_worker_connection_id("w1").await,
        case.db.ensure_open_worker_connection_id("w2").await,
        case.db.ensure_open_worker_connection_id("w3").await,
    );
    case.sql(NOTE_TRANSACTIONS).await;

    let mut results = None;
    let metrics = case
        .record_writer_metrics(async {
            results = Some(tokio::join!(
                case.graph.claim_build_batch("w1", w1, vec![first_good]),
                case.graph.claim_build_batch("w2", w2, vec![failing]),
                case.graph.claim_build_batch("w3", w3, vec![second_good]),
                case.graph.queue_build_output(report),
            ));
        })
        .await;
    let (first_good, failing, second_good, reported) = results.expect("the messages reply");

    assert!(
        savepoint_labels(&metrics).contains(&"claim_build_batch_of_one_worker"),
        "the failed attempt runs again with savepoints: {metrics:?}"
    );
    for step_kind in ["claim_build_batch", CLAIM_TRANSACTION_KIND] {
        assert_eq!(
            sample_count(&metrics, GRAPH_TRANSACTION_MS, step_kind),
            1,
            "{step_kind}: {metrics:?}"
        );
    }
    assert_eq!(
        sample_count(&metrics, GRAPH_TRANSACTION_RETRIES, CLAIM_TRANSACTION_KIND),
        0,
        "{metrics:?}"
    );

    for (worker, result) in [("w1", first_good), ("w3", second_good)] {
        let results = result.expect("the claims are written").results;
        assert_eq!(results, [BuildClaimResult::Claimed], "claims of {worker}");
    }
    assert!(failing.is_err(), "w2 alone gets the error: {failing:?}");
    reported.expect("the build output report is written");
    let claim_transactions: BTreeSet<String> = transactions_writing(&case, "dispatched_job")
        .await
        .into_iter()
        .collect();
    assert_eq!(
        claim_transactions.len(),
        1,
        "the claims of w1 and w3 commit in one transaction"
    );
    assert_eq!(case.status(B).await, BuildStatus::Completed, "sb(B)");
    assert_eq!(case.status(C).await, BuildStatus::Building, "sb(C)");
    assert_eq!(case.status(D).await, BuildStatus::Queued, "sb(D)");
    assert_eq!(case.status(Z).await, BuildStatus::Building, "sb(Z)");
    case.finish().await;
}

fn savepoint_labels(metrics: &[(&'static str, &'static str)]) -> Vec<&'static str> {
    metrics
        .iter()
        .filter(|(metric, _)| *metric == GRAPH_SAVEPOINT_COUNT)
        .map(|(_, label)| *label)
        .collect()
}

fn sample_count(metrics: &[(&'static str, &'static str)], metric: &str, label: &str) -> usize {
    metrics
        .iter()
        .filter(|(recorded, recorded_label)| *recorded == metric && *recorded_label == label)
        .count()
}

#[tokio::test]
async fn a_flush_without_a_failing_step_opens_no_savepoint() {
    let e1 = EvaluationId::now_v7();
    let seed = queued_build(
        queued_build(
            chain(e1).derivation(B).build_status(BuildStatus::Completed),
            C,
            C_OUT,
        ),
        D,
        D_OUT,
    );
    let case = Case::start_with_unstored_outputs(seed, 1).await;
    let (w1, w2) = (
        case.db.ensure_open_worker_connection_id("w1").await,
        case.db.ensure_open_worker_connection_id("w2").await,
    );
    let (claim_of_c, claim_of_d) = (
        case.make_build_claim(e1, C, None).await,
        case.make_build_claim(e1, D, None).await,
    );
    let ready = case.sb_ids(&[C]).await;

    let metrics = case
        .record_writer_metrics(async {
            case.graph.queue_ready_stamp(ready, Vec::new());
            let (of_c, of_d, of_b, of_source) = tokio::join!(
                case.graph.claim_build_batch("w1", w1, vec![claim_of_c]),
                case.graph.claim_build_batch("w2", w2, vec![claim_of_d]),
                case.commit_nar_result(with_references(nar(B_OUT, "b"), &[(B_OUT, "b")])),
                case.commit_nar_result(nar(SOURCE, "source")),
            );
            for (worker, claimed) in [("w1", of_c), ("w2", of_d)] {
                let results = claimed.expect("the claims are written").results;
                assert_eq!(results, [BuildClaimResult::Claimed], "claims of {worker}");
            }
            of_b.expect("the NAR of B is committed");
            of_source.expect("the NAR of the source is committed");
            let dispatched_job = case.open_assignment(C).await.expect("a dispatch of C").id;
            case.graph.queue_build_context(crate::messages::BuildStart {
                dispatched_job,
                substitute: false,
                build_context: serde_json::json!({}),
            });
            case.built_outputs(C, vec![reported_output(C_OUT, "c")], false)
                .await;
            case.build_completed(C).await;
        })
        .await;

    assert_eq!(savepoint_labels(&metrics), Vec::<&str>::new());
    for step_kind in ["ready_stamp_write", "claim_build_batch", "build_context"] {
        assert_eq!(
            sample_count(&metrics, GRAPH_TRANSACTION_MS, step_kind),
            1,
            "{step_kind}: {metrics:?}"
        );
    }
    assert!(case.sb(B).await.fetchable, "sb(B).fetchable");
    assert!(case.sb(C).await.ready_at.is_some(), "sb(C).ready_at set");
    assert_eq!(case.status(A).await, BuildStatus::Queued, "sb(A)");
    assert_eq!(case.status(D).await, BuildStatus::Building, "sb(D)");
    case.zero_drift("after the flush").await;
    case.finish().await;
}

fn received_claim_cluster_messages() -> i64 {
    gradient_util::telemetry::STATS
        .snapshot()
        .into_iter()
        .filter(|(key, _)| {
            key.metric == gradient_util::telemetry::metric::GRAPH_WRITER_MESSAGES_RECEIVED
                && key.label == "claim_cluster"
        })
        .map(|(_, agg)| agg.count)
        .sum()
}

#[tokio::test]
async fn every_received_graph_message_is_counted_once() {
    let _claims = CLUSTER_CLAIM_TEST_LOCK.lock().await;
    let case = Case::start(shape().evaluation(EvaluationId::now_v7())).await;
    let before = received_claim_cluster_messages();

    for _ in 0..3 {
        let claim = crate::messages::ClusterClaim {
            cluster: gradient_entity::ids::ClusterJobId::now_v7(),
            attempt: gradient_entity::ids::ClusterAttemptId::now_v7(),
            now: gradient_types::now(),
            members: Vec::new(),
        };
        case.graph
            .claim_cluster(claim)
            .await
            .expect("the graph writer answers the empty claim");
    }

    assert_eq!(received_claim_cluster_messages() - before, 3);
    case.finish().await;
}

fn one_hundred_walked_derivations(group: usize) -> Vec<DiscoveredDerivation> {
    (group * 100..(group + 1) * 100)
        .map(|i| with_output(drv(&format!("{i:032}-g{i}.drv"), &[]), &format!("w{i:031}")))
        .collect()
}

#[tokio::test]
async fn m_a_build_output_queued_behind_four_record_groups_commits_after_the_first() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        chain(e1)
            .derivation(B)
            .build_status(BuildStatus::Building)
            .attempt(AttemptOutcome::Running, None)
            .open_assignment(),
    )
    .await;
    let mut batches = Vec::new();
    for group in 0..4 {
        batches.push(case.tasked(e1, one_hundred_walked_derivations(group)).await);
    }
    let report = QueuedBuildOutput {
        shared_build: case.sb(B).await.id,
        dispatched_job: case.open_assignment(B).await.expect("a dispatch").id,
        outputs: vec![reported_output(B_OUT, "b")],
        metrics: None,
        substituted: false,
        used_compile_cache: false,
        other_derivations_on_worker: Vec::new(),
    };
    RECORD_ROW_BUDGET_OVERRIDE.set(Some(100));

    let kinds = case
        .record_writer_order(async {
            let mut recorded = Vec::new();
            for batch in batches {
                let (reply, replied) = tokio::sync::oneshot::channel();
                case.writer
                    .send_message(GraphMsg::Record(batch, reply.into()))
                    .expect("the graph writer takes the batch");
                recorded.push(replied);
            }
            let mut recorded = recorded.into_iter();
            recorded
                .next()
                .expect("four batches")
                .await
                .unwrap()
                .expect("the first batch is written");
            let (reply, reported) = tokio::sync::oneshot::channel();
            case.writer
                .send_message(GraphMsg::BuildOutput(report, reply.into()))
                .expect("the graph writer takes the build output");
            for replied in recorded {
                replied.await.unwrap().expect("the batch is written");
            }
            reported
                .await
                .unwrap()
                .expect("the build output is written");
        })
        .await;

    RECORD_ROW_BUDGET_OVERRIDE.set(None);
    let build_output_position = kinds.iter().position(|kind| *kind == "build_output");
    assert!(
        build_output_position.is_some_and(|position| position < 3),
        "{kinds:?}"
    );
    assert_eq!(kinds.iter().filter(|kind| **kind == "record").count(), 4);
    case.finish().await;
}

const NOTE_STATEMENTS: &str = "
    CREATE TABLE statement_log (id serial, source text, top_level text);
    CREATE FUNCTION note_statement() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN
        INSERT INTO statement_log (source, top_level) VALUES (TG_ARGV[0], pg_current_xact_id()::text);
        RETURN NULL;
    END $$;
    CREATE TRIGGER note_graph_version AFTER UPDATE OF graph_version ON evaluation
        FOR EACH STATEMENT EXECUTE FUNCTION note_statement('graph_version');
    CREATE TRIGGER note_derivation_build AFTER INSERT OR UPDATE ON derivation_build
        FOR EACH STATEMENT EXECUTE FUNCTION note_statement('derivation_build');
";

pub(super) async fn output_report(
    case: &Case,
    path: &str,
    output: &str,
    name: &str,
) -> QueuedBuildOutput {
    QueuedBuildOutput {
        shared_build: case.sb(path).await.id,
        dispatched_job: case.open_assignment(path).await.expect("a dispatch").id,
        outputs: vec![reported_output(output, name)],
        metrics: None,
        substituted: false,
        used_compile_cache: false,
        other_derivations_on_worker: Vec::new(),
    }
}

#[tokio::test]
async fn an_output_report_with_an_invalid_text_does_not_fail_the_other_reports() {
    let e1 = EvaluationId::now_v7();
    let building = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building);
    let case = Case::start(
        building_with_open_dispatch(building_with_open_dispatch(building, B, B_OUT), C, C_OUT)
            .cached_output(B)
            .cached_output(C),
    )
    .await;
    let mut of_b = output_report(&case, B, B_OUT, "b").await;
    of_b.outputs[0].products = vec![types::BuildProduct {
        file_type: "file".into(),
        subtype: "doc".into(),
        name: "bad\0name".into(),
        path: format!("/nix/store/{B_OUT}-b/file"),
        size: Some(1),
    }];
    let of_c = output_report(&case, C, C_OUT, "c").await;

    let (b, c) = together(
        case.graph.queue_build_output(of_b),
        case.graph.queue_build_output(of_c),
    )
    .await;

    assert!(b.is_err(), "the invalid report is refused: {b:?}");
    c.expect("the output of c is written");
    assert_eq!(case.status(C).await, BuildStatus::Completed, "sb(C)");
    case.finish().await;
}

#[tokio::test]
async fn a_refused_completion_does_not_fail_the_other_completions() {
    let e1 = EvaluationId::now_v7();
    let building = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building);
    let case = Case::start(
        building_with_open_dispatch(building_with_open_dispatch(building, B, B_OUT), C, C_OUT)
            .cached_output(B)
            .cached_output(C),
    )
    .await;
    let mut completions = Vec::new();
    for path in [B, C] {
        completions.push(BuildCompleted {
            shared_build: case.sb(path).await.id,
            dispatched_job: case.open_assignment(path).await.expect("a dispatch").id,
            received_at: gradient_types::now(),
        });
    }
    let refused = completions[0].dispatched_job;
    case.sql(&format!(
        "CREATE FUNCTION refuse_close() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'refused'; END $$;
         CREATE TRIGGER refuse_close BEFORE UPDATE ON dispatched_job
             FOR EACH ROW WHEN (NEW.id = '{refused}') EXECUTE FUNCTION refuse_close();"
    ))
    .await;
    let mut completions = completions.into_iter();

    let (b, c) = together(
        case.graph
            .queue_build_result(completions.next().expect("B")),
        case.graph
            .queue_build_result(completions.next().expect("C")),
    )
    .await;

    assert!(b.is_err(), "the refused completion: {b:?}");
    c.expect("the completion of c is written");
    assert_eq!(case.status(C).await, BuildStatus::Completed, "sb(C)");
    case.finish().await;
}

#[tokio::test]
async fn a_transaction_whose_connection_ended_is_repeated_on_a_new_connection() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let walk = &case.tasked(e1, vec![entry_point(A, A_OUT, "pkg.a")]).await;
    let attempts = &AtomicU32::new(0);

    let written = case
        .run_in_transaction_with_limits(
            DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS,
            move |scoped| async move {
                Case::walk_in(&scoped, walk).await?;
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    scoped
                        .worker_db
                        .execute_unprepared("SELECT pg_terminate_backend(pg_backend_pid())")
                        .await?;
                }
                Ok(())
            },
        )
        .await;

    written.expect("the second attempt commits");
    assert_eq!(attempts.load(Ordering::SeqCst), 2, "attempts");
    assert!(case.find_derivation(A).await.is_some(), "derivation(A)");
    case.finish().await;
}

#[tokio::test]
async fn a_transaction_bumps_each_evaluation_once_as_its_last_statement() {
    let e1 = EvaluationId::now_v7();
    let building = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building);
    let open = queued_build(building, D, D_OUT);
    let case = Case::start(
        building_with_open_dispatch(building_with_open_dispatch(open, B, B_OUT), C, C_OUT)
            .cached_output(B)
            .cached_output(C),
    )
    .await;
    let (of_b, of_c) = (
        output_report(&case, B, B_OUT, "b").await,
        output_report(&case, C, C_OUT, "c").await,
    );
    case.sql(NOTE_STATEMENTS).await;
    let before = case.gv(e1).await;

    let (b, c) = together(
        case.graph.queue_build_output(of_b),
        case.graph.queue_build_output(of_c),
    )
    .await;

    b.expect("the output of b is written");
    c.expect("the output of c is written");
    assert_eq!(case.status(B).await, BuildStatus::Completed, "sb(B)");
    assert_eq!(case.status(C).await, BuildStatus::Completed, "sb(C)");
    let bumps = case
        .db
        .texts(
            "SELECT id::text || ' ' || top_level FROM statement_log WHERE source = 'graph_version'",
        )
        .await;
    assert_eq!(bumps.len(), 1, "{bumps:?}");
    let (bump, transaction) = bumps[0].split_once(' ').expect("an id and a transaction");
    let later_build_statements = case
        .count(&format!(
            "SELECT count(*) FROM statement_log WHERE source = 'derivation_build' \
             AND top_level = '{transaction}' AND id > {bump}"
        ))
        .await;
    assert_eq!(later_build_statements, 0, "the bump is the last statement");
    assert_eq!(case.gv(e1).await, before + 1);
    case.finish().await;
}

#[tokio::test]
async fn a_rolled_back_savepoint_bumps_no_evaluation() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let of_e1 = queued_build(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building),
        D,
        D_OUT,
    );
    let case = Case::start(queued_build(
        of_e1
            .evaluation(e2)
            .evaluation_status(EvaluationStatus::Building),
        Z,
        Z_OUT,
    ))
    .await;
    let failing = case.make_build_claim(e1, D, None).await;
    let good = case.make_build_claim(e2, Z, None).await;
    let (w1, w2) = (
        case.db.ensure_open_worker_connection_id("w1").await,
        case.db.ensure_open_worker_connection_id("w2").await,
    );
    case.sql(
        "CREATE FUNCTION refuse_w1() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF NEW.worker_id = 'w1' THEN RAISE EXCEPTION 'refused'; END IF;
             RETURN NEW;
         END $$;
         CREATE TRIGGER refuse_w1 BEFORE INSERT ON phase_event
             FOR EACH ROW EXECUTE FUNCTION refuse_w1();",
    )
    .await;
    let (first, second) = (case.gv(e1).await, case.gv(e2).await);

    let (failed, claimed) = together(
        case.graph.claim_build_batch("w1", w1, vec![failing]),
        case.graph.claim_build_batch("w2", w2, vec![good]),
    )
    .await;

    assert!(failed.is_err(), "{failed:?}");
    let results = claimed.expect("the claim of w2 is written").results;
    assert_eq!(results, [BuildClaimResult::Claimed]);
    assert_eq!(case.status(D).await, BuildStatus::Queued, "sb(D)");
    assert_eq!(case.gv(e1).await, first, "the refused claim");
    assert_eq!(case.gv(e2).await, second + 1, "the written claim");
    case.finish().await;
}
