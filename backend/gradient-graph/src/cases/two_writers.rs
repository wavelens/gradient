/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::join_all;
use gradient_db::graph::consistency::{
    BuildGraphConsistencyCheckStep, ConsistencyCheckRepairScopeChunkProgress,
};
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{DerivationId, EvaluationId};
use gradient_entity::{derivation, derivation_build};
use gradient_fixtures::shape::{Shape, shape};
use gradient_util::telemetry::metric::GRAPH_TRANSACTION_RETRIES;
use gradient_wire::types::{BuildFailureKind, DiscoveredDerivation};
use ractor::RpcReplyPort;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use tokio::sync::{Notify, oneshot};

use super::writer::{
    TEST_PARENT_DERIVATIONS_WAITING, add_parent_derivations, building_with_open_dispatch,
    count_queued_parent_builds, entry_point, output_report, wait_for_unblocked_parents,
};
use super::{
    A, A_OUT, A1, A1_OUT, A2, A2_OUT, B, B_OUT, Case, D, D_OUT, P, P_OUT, X, X_OUT, chain, drv,
    drv_nar, nar, narinfo, reported_output, with_attr, with_output, with_references,
};
use crate::messages::{
    BuildClaimResult, BuildCompleted, Demotion, GcRequest, NarCommit, OrphanCause, RecordReport,
    RequeueScope, Transition,
};
use crate::test_ctx::Batch;
use crate::writer::{
    CLAIM_TRANSACTION_KIND, GraphMsg, GraphWriterTransactionLimits, MAINTENANCE_WAIT_OVERRIDE,
    MAX_BUILDS_PER_RECHECK, RECORD_ROW_BUDGET_OVERRIDE, WAIT_AFTER_LAST_STATEMENT,
    compute_builds_needed_again, transact,
};

const REPLY_WAIT: Duration = Duration::from_secs(2);
const LAYERS: usize = 6;
const LAYER_WIDTH: usize = 50;

pub(super) fn pause_before_commit(kind: &'static str) -> Arc<Notify> {
    let release = Arc::new(Notify::new());
    WAIT_AFTER_LAST_STATEMENT.set(Some((kind, Arc::clone(&release))));
    release
}

pub(super) async fn until_paused() {
    tokio::time::timeout(Duration::from_secs(10), async {
        while WAIT_AFTER_LAST_STATEMENT.with_borrow(Option::is_some) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the transaction pauses after its last statement");
}

fn ask<T>(
    case: &Case,
    message: impl FnOnce(RpcReplyPort<anyhow::Result<T>>) -> GraphMsg,
) -> oneshot::Receiver<anyhow::Result<T>> {
    let (reply, replied) = oneshot::channel();
    case.writer
        .send_message(message(reply.into()))
        .expect("the graph writer takes the message");
    replied
}

async fn answer<T>(replied: oneshot::Receiver<anyhow::Result<T>>, what: &str) -> T {
    tokio::time::timeout(Duration::from_secs(30), replied)
        .await
        .unwrap_or_else(|_| panic!("{what} has no reply"))
        .unwrap_or_else(|_| panic!("{what} lost its reply"))
        .unwrap_or_else(|e| panic!("{what} failed: {e:#}"))
}

async fn answer_while_paused<T>(replied: oneshot::Receiver<anyhow::Result<T>>, what: &str) -> T {
    tokio::time::timeout(REPLY_WAIT, replied)
        .await
        .unwrap_or_else(|_| panic!("{what} waits for the open record group"))
        .unwrap_or_else(|_| panic!("{what} lost its reply"))
        .unwrap_or_else(|e| panic!("{what} failed: {e:#}"))
}

async fn still_open<T>(replied: &mut oneshot::Receiver<anyhow::Result<T>>) -> bool {
    tokio::time::sleep(Duration::from_millis(300)).await;
    matches!(replied.try_recv(), Err(oneshot::error::TryRecvError::Empty))
}

fn walked_derivations(count: usize) -> Vec<DiscoveredDerivation> {
    (0..count)
        .map(|i| with_output(drv(&format!("{i:032}-g{i}.drv"), &[]), &format!("w{i:031}")))
        .collect()
}

async fn nar_of(case: &Case, evaluation: EvaluationId, commit: NarCommit) -> NarCommit {
    let commit = NarCommit {
        producer: case
            .make_worker_producer_for_evaluation_project(evaluation)
            .await,
        ..commit
    };
    crate::testing::write_commit_compressed_object_to_object_storage(&case.ctx, &commit).await;
    commit
}

async fn completion_of(case: &Case, path: &str) -> BuildCompleted {
    BuildCompleted {
        shared_build: case.sb(path).await.id,
        dispatched_job: case.open_assignment(path).await.expect("a dispatch").id,
        received_at: gradient_types::now(),
    }
}

#[tokio::test]
async fn w_a_build_output_commits_while_a_record_group_of_its_evaluation_is_open() {
    let e1 = EvaluationId::now_v7();
    let case =
        Case::start(building_with_open_dispatch(shape().evaluation(e1), B, B_OUT).cached_output(B))
            .await;
    let walk = case.tasked(e1, walked_derivations(50)).await;
    let of_b = output_report(&case, B, B_OUT, "b").await;
    let completed = completion_of(&case, B).await;
    let release = pause_before_commit("record");

    let kinds = case
        .record_writer_order(async {
            let recorded = ask(&case, |reply| GraphMsg::Record(walk, reply));
            until_paused().await;
            let output = ask(&case, |reply| GraphMsg::BuildOutput(of_b, reply));
            answer_while_paused(output, "the build output").await;
            let completion = ask(&case, |reply| GraphMsg::BuildCompleted(completed, reply));
            answer_while_paused(completion, "the job completion").await;
            release.notify_one();
            answer(recorded, "the batch").await;
        })
        .await;

    assert_eq!(kinds, ["build_output", "build_completed", "record"]);
    assert_eq!(case.status(B).await, BuildStatus::Completed, "sb(B)");
    case.finish().await;
}

#[tokio::test]
async fn w_a_nar_commit_for_a_queued_path_follows_its_batch_and_holds_no_completion() {
    let e1 = EvaluationId::now_v7();
    let case =
        Case::start(building_with_open_dispatch(shape().evaluation(e1), B, B_OUT).cached_output(B))
            .await;
    let walk = case.tasked(e1, vec![entry_point(A, A_OUT, "pkg.a")]).await;
    let commit = nar_of(&case, e1, with_references(nar(A_OUT, "a"), &[(A_OUT, "a")])).await;
    let completed = completion_of(&case, B).await;
    let shared_build_of_b = case.sb(B).await.id;
    let release = pause_before_commit("record");

    let kinds = case
        .record_writer_order(async {
            let recorded = ask(&case, |reply| GraphMsg::Record(walk, reply));
            until_paused().await;
            let mut committed = ask(&case, |reply| GraphMsg::CommitNar(commit, reply));
            let completion = ask(&case, |reply| GraphMsg::BuildCompleted(completed, reply));
            answer_while_paused(completion, "the job completion of B").await;
            assert_eq!(
                case.status(B).await,
                BuildStatus::Completed,
                "sb(B) before the release"
            );
            let orphaned = ask(&case, |reply| {
                GraphMsg::Transition(
                    crate::test_ctx::worker_loss(
                        vec![shared_build_of_b],
                        OrphanCause::AssignmentNotAccepted,
                    ),
                    reply,
                )
            });
            answer_while_paused(orphaned, "the orphan transition of B").await;
            assert_eq!(
                case.status(B).await,
                BuildStatus::Completed,
                "sb(B) after the orphan"
            );
            assert!(
                still_open(&mut committed).await,
                "the NAR commit waits for its batch"
            );
            release.notify_one();
            answer(recorded, "the batch").await;
            answer(committed, "the NAR commit").await;
        })
        .await;

    assert!(kinds.ends_with(&["record", "commit_nar"]), "{kinds:?}");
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

async fn dependent_of_completing_dependency(pause_record: bool) {
    let e1 = EvaluationId::now_v7();
    let case =
        Case::start(building_with_open_dispatch(shape().evaluation(e1), D, D_OUT).cached_output(D))
            .await;
    let of_p = with_attr(with_output(drv(P, &[D]), P_OUT), "pkg.p");
    let walk = Batch {
        inline_drv_nar_commits: vec![nar_of(&case, e1, drv_nar(P)).await],
        ..case.tasked(e1, vec![of_p]).await
    };
    let of_d = output_report(&case, D, D_OUT, "d").await;
    case.ctx.memory.startable_set.take();

    if pause_record {
        let release = pause_before_commit("record");
        let recorded = ask(&case, |reply| GraphMsg::Record(walk, reply));
        until_paused().await;
        let mut output = ask(&case, |reply| GraphMsg::BuildOutput(of_d, reply));
        assert!(
            still_open(&mut output).await,
            "the output of D waits for the key of D"
        );
        release.notify_one();
        answer(recorded, "the batch").await;
        answer(output, "the output of D").await;
    } else {
        let release = pause_before_commit("build_output");
        let output = ask(&case, |reply| GraphMsg::BuildOutput(of_d, reply));
        until_paused().await;
        let mut recorded = ask(&case, |reply| GraphMsg::Record(walk, reply));
        assert!(
            still_open(&mut recorded).await,
            "the batch waits for the key of D"
        );
        release.notify_one();
        answer(output, "the output of D").await;
        answer(recorded, "the batch").await;
    }
    case.upstream_probed(&[P]).await;

    let p = case.sb(P).await;
    assert_eq!(
        (p.blocking_deps, p.status),
        (0, BuildStatus::Queued),
        "sb(P)"
    );
    let entered = case.ctx.memory.startable_set.take().entered;
    assert!(entered.contains(&p.derivation), "P is startable");
    case.zero_drift("after both commits").await;
    case.finish().await;
}

#[tokio::test]
async fn w_a_dependent_recorded_while_its_dependency_completes_is_not_left_blocked() {
    dependent_of_completing_dependency(true).await;
}

#[tokio::test]
async fn w_a_dependent_recorded_while_its_dependency_completes_is_not_left_blocked_when_the_output_commits_last()
 {
    dependent_of_completing_dependency(false).await;
}

fn unfetchable_completed_dependency_with_waiting_parents(evaluation: EvaluationId) -> Shape {
    add_parent_derivations(
        shape()
            .evaluation(evaluation)
            .derivation(D)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(D_OUT)
            .build_status(BuildStatus::Completed),
        D,
    )
}

async fn commit_nar_outside_writer(case: &Case, evaluation: EvaluationId) {
    let commit = nar_of(
        case,
        evaluation,
        with_references(nar(D_OUT, "d"), &[(D_OUT, "d")]),
    )
    .await;
    let existing_object_keys = crate::nar::find_object_keys_in_storage_at_batch_start(
        &case.ctx,
        std::slice::from_ref(&commit),
    )
    .await;
    let mut context_with_fresh_parents_blocked_notification = case.ctx.clone();
    context_with_fresh_parents_blocked_notification
        .memory
        .parents_still_blocked = Default::default();
    transact(
        &context_with_fresh_parents_blocked_notification,
        GraphWriterTransactionLimits::for_message_kind("commit_nar"),
        |scoped| {
            let (commit, existing_object_keys) = (&commit, &existing_object_keys);
            async move { crate::nar::commit(&scoped, commit, existing_object_keys).await }
        },
    )
    .await
    .expect("the output of D is committed");
}

async fn run_parent_unblock_transaction(case: &Case) {
    case.run_in_transaction_with_limits(
        GraphWriterTransactionLimits::for_message_kind("unblock_parents"),
        |scoped| async move {
            let dependencies =
                gradient_db::graph::can_start::find_unblock_dependency_ids(&scoped.worker_db)
                    .await?;
            let unblocked = gradient_db::graph::can_start::unblock_parent_builds(
                &scoped.worker_db,
                &dependencies,
            )
            .await?;
            gradient_db::status::emit_transition_effects(&scoped, &unblocked.changes).await?;
            Ok(())
        },
    )
    .await
    .expect("the step outside the graph writer commits");
}

async fn count_sessions_waiting_on_lock(case: &Case) -> i64 {
    case.count(
        "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'",
    )
    .await
}

pub(super) async fn until_sessions_wait_on_lock(case: &Case, expected: i64) -> i64 {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let waiting = count_sessions_waiting_on_lock(case).await;
        if waiting == expected || Instant::now() >= deadline {
            return waiting;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn record_two_parents_with_commit_order(record_commits_first: bool) {
    let e1 = EvaluationId::now_v7();
    let below = DerivationId::now_v7();
    let case = Case::start_with_unstored_outputs(
        unfetchable_completed_dependency_with_waiting_parents(e1),
        1,
    )
    .await;
    let (hash_of_p, _) = P.split_once('-').expect("a store path");
    case.sql(&format!(
        "INSERT INTO derivation (id, hash, name, architecture, inputs_recorded, created_at) \
         VALUES ('{below}', '{hash_of_p}', 'p', '', false, now())"
    ))
    .await;
    commit_nar_outside_writer(&case, e1).await;
    let unblocked_up_to = case
        .sb(D)
        .await
        .last_unblocked_parent_id
        .expect("the first step leaves parents of D blocked");
    assert!(below < unblocked_up_to, "P sorts below the position");
    let walk = Batch {
        inline_drv_nar_commits: vec![
            nar_of(&case, e1, drv_nar(P)).await,
            nar_of(&case, e1, drv_nar(X)).await,
        ],
        ..case
            .tasked(
                e1,
                vec![
                    with_attr(with_output(drv(P, &[D]), P_OUT), "pkg.p"),
                    with_attr(with_output(drv(X, &[D]), X_OUT), "pkg.x"),
                ],
            )
            .await
    };

    let metrics = case
        .record_writer_metrics(async {
            if record_commits_first {
                let release = pause_before_commit("record");
                let recorded = ask(&case, |reply| GraphMsg::Record(walk, reply));
                until_paused().await;
                case.writer
                    .send_message(GraphMsg::UnblockMoreParents)
                    .expect("the graph writer takes the message");
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert_eq!(
                    count_queued_parent_builds(&case).await,
                    250,
                    "the step waits for the key of D"
                );
                release.notify_one();
                answer(recorded, "the batch").await;
            } else {
                let release = pause_before_commit("unblock_parents");
                let step = run_parent_unblock_transaction(&case);
                let commit_blocked_by_lock = async {
                    until_paused().await;
                    let mut recorded = ask(&case, |reply| GraphMsg::Record(walk, reply));
                    assert!(
                        still_open(&mut recorded).await,
                        "the batch waits for the key of D"
                    );
                    assert_eq!(
                        until_sessions_wait_on_lock(&case, 1).await,
                        1,
                        "the seed of the batch waits on the row of D"
                    );
                    release.notify_one();
                    answer(recorded, "the batch").await;
                };
                tokio::join!(step, commit_blocked_by_lock);
                case.writer
                    .send_message(GraphMsg::UnblockMoreParents)
                    .expect("the graph writer takes the message");
            }
            wait_for_unblocked_parents(&case).await;
        })
        .await;
    case.upstream_probed(&[P, X]).await;
    let entered = case.ctx.memory.startable_set.take().entered;

    assert_eq!(case.db.id_of(P).await, below, "P keeps the id of its stub");
    assert!(
        case.db.id_of(X).await > unblocked_up_to,
        "X sorts above the position"
    );
    assert_eq!(
        count_queued_parent_builds(&case).await,
        TEST_PARENT_DERIVATIONS_WAITING as i64
    );
    for path in [P, X] {
        let parent = case.sb(path).await;
        assert_eq!(
            (parent.blocking_deps, parent.status),
            (0, BuildStatus::Queued),
            "sb({path})"
        );
        assert!(entered.contains(&parent.derivation), "{path} is startable");
    }
    assert_eq!(
        case.count("SELECT count(*) FROM derivation_build WHERE blocking_deps < 0")
            .await,
        0
    );
    let retries = metrics
        .iter()
        .filter(|(metric, _)| *metric == GRAPH_TRANSACTION_RETRIES)
        .count();
    assert!(retries <= 1, "{metrics:?}");
    case.zero_drift("after both commits").await;
    case.finish().await;
}

#[tokio::test]
async fn w_a_dependent_recorded_between_two_steps_is_not_left_blocked() {
    record_two_parents_with_commit_order(true).await;
}

#[tokio::test]
async fn w_a_dependent_recorded_between_two_steps_is_not_left_blocked_when_the_step_commits_last() {
    record_two_parents_with_commit_order(false).await;
}

#[tokio::test]
async fn w_a_started_writer_continues_parents_left_blocked() {
    let e1 = EvaluationId::now_v7();
    let mut case = Case::start_with_unstored_outputs(
        unfetchable_completed_dependency_with_waiting_parents(e1),
        1,
    )
    .await;
    case.writer
        .kill_and_wait(None)
        .await
        .expect("the graph writer stops");
    commit_nar_outside_writer(&case, e1).await;
    assert_eq!(
        count_queued_parent_builds(&case).await,
        250,
        "before the start"
    );

    case.writer = case
        .graph
        .spawn(case.ctx.clone(), None, None)
        .await
        .expect("the graph writer starts");
    wait_for_unblocked_parents(&case).await;

    assert_eq!(
        count_queued_parent_builds(&case).await,
        TEST_PARENT_DERIVATIONS_WAITING as i64
    );
    assert_eq!(case.sb(D).await.last_unblocked_parent_id, None, "sb(D)");
    case.zero_drift("after the start").await;
    case.finish().await;
}

fn abort_of(evaluation: EvaluationId) -> Transition {
    Transition::AbortEvaluationSharedBuilds {
        evaluation,
        hard: true,
    }
}

#[tokio::test]
async fn w_an_evaluation_abort_behind_a_batch_aborts_the_builds_of_that_batch() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let walk = case
        .tasked(
            e1,
            vec![
                with_attr(with_output(drv(A, &[B]), A_OUT), "pkg.a"),
                with_output(drv(B, &[]), B_OUT),
            ],
        )
        .await;
    let release = pause_before_commit("record");

    let kinds = case
        .record_writer_order(async {
            let recorded = ask(&case, |reply| GraphMsg::Record(walk, reply));
            until_paused().await;
            case.set_evaluation_status(e1, EvaluationStatus::Aborted)
                .await;
            let mut aborted = ask(&case, |reply| GraphMsg::Transition(abort_of(e1), reply));
            assert!(
                still_open(&mut aborted).await,
                "the abort waits for the open record group"
            );
            release.notify_one();
            answer(recorded, "the batch").await;
            answer(aborted, "the abort").await;
        })
        .await;

    assert_eq!(kinds, ["record", "transition"]);
    for path in [A, B] {
        let status = case.status(path).await;
        assert!(
            !matches!(status, BuildStatus::Created | BuildStatus::Queued),
            "sb({path}) is {status:?}"
        );
    }
    case.finish().await;
}

#[tokio::test]
async fn w_an_evaluation_abort_skips_the_queued_batches_of_its_evaluation_and_runs_after_the_open_group()
 {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(shape().evaluation(e1).evaluation(e2)).await;
    let open = case.tasked(e1, walked_derivations(20)).await;
    let queued_of_e1 = [
        case.tasked(e1, vec![entry_point(A, A_OUT, "pkg.a")]).await,
        case.tasked(e1, vec![entry_point(B, B_OUT, "pkg.b")]).await,
    ];
    let of_e2 = case.tasked(e2, vec![entry_point(X, X_OUT, "pkg.x")]).await;
    let release = pause_before_commit("record");

    let kinds = case
        .record_writer_order(async {
            let recorded = ask(&case, |reply| GraphMsg::Record(open, reply));
            until_paused().await;
            let skipped: Vec<_> = queued_of_e1
                .into_iter()
                .map(|batch| ask(&case, |reply| GraphMsg::Record(batch, reply)))
                .collect();
            let recorded_e2 = ask(&case, |reply| GraphMsg::Record(of_e2, reply));
            case.set_evaluation_status(e1, EvaluationStatus::Aborted)
                .await;
            let mut aborted = ask(&case, |reply| GraphMsg::Transition(abort_of(e1), reply));
            assert!(
                still_open(&mut aborted).await,
                "the abort waits for the open record group"
            );
            release.notify_one();
            let report: RecordReport = answer(recorded, "the open batch").await;
            assert!(!report.skipped, "{report:?}");
            for replied in skipped {
                let report: RecordReport = answer(replied, "a queued batch").await;
                assert!(report.skipped, "{report:?}");
            }
            answer(aborted, "the abort").await;
            let report: RecordReport = answer(recorded_e2, "the batch of e2").await;
            assert!(!report.skipped, "{report:?}");
        })
        .await;

    assert_eq!(kinds, ["record", "transition", "record"]);
    case.finish().await;
}

#[tokio::test]
async fn w_a_recheck_keeps_the_builds_that_earlier_transactions_committed() {
    let case = Case::start(shape()).await;
    let (graph_writer, record_writer) = gradient_db::context::UnneededBuilds::new_writer_pair();
    let mut ctx = case.ctx.clone();
    ctx.memory.builds_to_recheck = graph_writer;
    let earlier = DerivationId::now_v7();
    let record_writer_transaction = record_writer.start_transaction();
    let transaction = ctx.memory.builds_to_recheck.start_transaction();
    ctx.memory
        .builds_to_recheck
        .publish(&transaction, [earlier]);
    drop((transaction, record_writer_transaction));
    let rechecked: Vec<DerivationId> = (0..=MAX_BUILDS_PER_RECHECK)
        .map(|_| DerivationId::now_v7())
        .collect();

    let after_limit = compute_builds_needed_again(&ctx, None, rechecked.clone()).await;

    assert_eq!(after_limit, rechecked[MAX_BUILDS_PER_RECHECK..]);
    assert_eq!(ctx.memory.builds_to_recheck.take_committed(), [earlier]);
    case.finish().await;
}

#[tokio::test]
async fn w_a_batch_behind_an_evaluation_abort_is_skipped() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let walk = case.tasked(e1, vec![entry_point(A, A_OUT, "pkg.a")]).await;
    case.set_evaluation_status(e1, EvaluationStatus::Aborted)
        .await;

    let aborted = ask(&case, |reply| GraphMsg::Transition(abort_of(e1), reply));
    let recorded = ask(&case, |reply| GraphMsg::Record(walk, reply));

    answer(aborted, "the abort").await;
    let report: RecordReport = answer(recorded, "the batch").await;
    assert!(report.skipped, "{report:?}");
    case.finish().await;
}

#[tokio::test]
async fn w_maintenance_starts_after_the_open_record_group() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let walk = case.tasked(e1, vec![entry_point(A, A_OUT, "pkg.a")]).await;
    let release = pause_before_commit("record");

    let recorded = ask(&case, |reply| GraphMsg::Record(walk, reply));
    until_paused().await;
    let mut collected = ask(&case, |reply| {
        GraphMsg::Gc(
            GcRequest::OrphanObjects {
                object_storage_keys: Vec::new(),
            },
            reply,
        )
    });

    assert!(
        still_open(&mut collected).await,
        "the Gc waits for the record group"
    );
    release.notify_one();
    answer(recorded, "the batch").await;
    answer(collected, "the Gc").await;
    case.finish().await;
}

#[tokio::test]
async fn w_overdue_maintenance_runs_between_two_queued_record_groups() {
    MAINTENANCE_WAIT_OVERRIDE.set(Some(Duration::ZERO));
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(shape().evaluation(e1).evaluation(e2)).await;
    let first = case.tasked(e1, vec![entry_point(A, A_OUT, "pkg.a")]).await;
    let second = case.tasked(e2, vec![entry_point(B, B_OUT, "pkg.b")]).await;

    let release_first = pause_before_commit("record");
    let first = ask(&case, |reply| GraphMsg::Record(first, reply));
    until_paused().await;
    let second = ask(&case, |reply| GraphMsg::Record(second, reply));
    let mut collected = ask(&case, |reply| {
        GraphMsg::Gc(
            GcRequest::OrphanObjects {
                object_storage_keys: Vec::new(),
            },
            reply,
        )
    });
    assert!(
        still_open(&mut collected).await,
        "the Gc waits for the open record group"
    );

    let release_second = pause_before_commit("record");
    release_first.notify_one();
    answer(first, "the first batch").await;
    until_paused().await;
    answer_while_paused(collected, "the overdue Gc").await;
    release_second.notify_one();
    answer(second, "the second batch").await;
    case.finish().await;
}

#[tokio::test]
async fn w_a_requeue_runs_while_a_record_group_is_open() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let walk = case.tasked(e1, vec![entry_point(A, A_OUT, "pkg.a")]).await;
    let release = pause_before_commit("record");

    let recorded = ask(&case, |reply| GraphMsg::Record(walk, reply));
    until_paused().await;
    let requeued = ask(&case, |reply| {
        GraphMsg::Requeue(RequeueScope::TransientRetries, reply)
    });

    answer_while_paused(requeued, "the requeue").await;
    release.notify_one();
    answer(recorded, "the batch").await;
    case.finish().await;
}

fn layer_number(layer: usize, index: usize) -> usize {
    layer * LAYER_WIDTH + index
}

fn layer_path(layer: usize, index: usize) -> String {
    format!("{:032}-l{layer}i{index}.drv", layer_number(layer, index))
}

fn layer_output(number: usize) -> String {
    format!("w{number:031}")
}

fn layer_derivation(layer: usize, index: usize) -> DiscoveredDerivation {
    let dependencies: Vec<String> = match layer {
        0 => Vec::new(),
        _ => [index, (index + 1) % LAYER_WIDTH]
            .map(|below| layer_path(layer - 1, below))
            .into(),
    };
    let dependencies: Vec<&str> = dependencies.iter().map(String::as_str).collect();
    with_attr(
        with_output(
            drv(&layer_path(layer, index), &dependencies),
            &layer_output(layer_number(layer, index)),
        ),
        &format!("pkg.l{layer}i{index}"),
    )
}

async fn record_and_probe_every_layer(case: &Case, evaluation: EvaluationId) {
    for layer in 0..LAYERS {
        let mut inline_drv_nar_commits = Vec::with_capacity(LAYER_WIDTH);
        for index in 0..LAYER_WIDTH {
            inline_drv_nar_commits
                .push(nar_of(case, evaluation, drv_nar(&layer_path(layer, index))).await);
        }
        let derivations = (0..LAYER_WIDTH)
            .map(|index| layer_derivation(layer, index))
            .collect();
        let walk = Batch {
            inline_drv_nar_commits,
            ..case.tasked(evaluation, derivations).await
        };
        case.walk(walk).await;
        let paths: Vec<String> = (0..LAYER_WIDTH)
            .map(|index| layer_path(layer, index))
            .collect();
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        case.upstream_probed(&paths).await;
    }
}

async fn shared_builds_by_hash(case: &Case) -> BTreeMap<String, derivation_build::Model> {
    let connection = case.db.connection();
    let builds = derivation_build::Entity::find()
        .all(&connection)
        .await
        .expect("the shared builds read");
    let hashes: HashMap<DerivationId, String> = derivation::Entity::find()
        .all(&connection)
        .await
        .expect("the derivations read")
        .into_iter()
        .map(|derivation| (derivation.id, derivation.hash))
        .collect();
    builds
        .into_iter()
        .map(|build| (hashes[&build.derivation].clone(), build))
        .collect()
}

struct QueuedLayerBuild {
    path: String,
    output: String,
    package: String,
}

async fn queued_layer_builds(case: &Case) -> Vec<QueuedLayerBuild> {
    let connection = case.db.connection();
    let queued: Vec<DerivationId> = derivation_build::Entity::find()
        .filter(derivation_build::Column::Status.eq(BuildStatus::Queued))
        .all(&connection)
        .await
        .expect("the queued builds read")
        .into_iter()
        .map(|build| build.derivation)
        .collect();
    derivation::Entity::find()
        .filter(derivation::Column::Id.is_in(queued))
        .all(&connection)
        .await
        .expect("the derivations read")
        .into_iter()
        .map(|derivation| {
            let number: usize = derivation.hash.parse().expect("a layer hash");
            let (layer, index) = (number / LAYER_WIDTH, number % LAYER_WIDTH);
            QueuedLayerBuild {
                path: layer_path(layer, index),
                output: layer_output(number),
                package: format!("l{layer}i{index}"),
            }
        })
        .collect()
}

async fn build_every_queued_build(case: &Case) {
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let builds = shared_builds_by_hash(case).await;
        let completed = builds
            .values()
            .filter(|build| build.status == BuildStatus::Completed)
            .count();
        if completed == LAYERS * LAYER_WIDTH {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "builds left unfinished: {builds:#?}"
        );
        let queued = queued_layer_builds(case).await;
        if queued.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
            continue;
        }
        let paths: Vec<&str> = queued.iter().map(|build| build.path.as_str()).collect();
        case.claim_batch(&paths).await;
        join_all(queued.iter().map(|build| async move {
            case.commit_nar(nar(&build.output, &build.package)).await;
            case.built_outputs(
                &build.path,
                vec![reported_output(&build.output, &build.package)],
                false,
            )
            .await;
            case.build_completed(&build.path).await;
        }))
        .await;
    }
}

fn graph_transaction_retries() -> i64 {
    let kinds = [
        "record",
        "commit_nar",
        "build_output",
        "build_completed",
        "upstream_probed",
        "need_recheck",
        CLAIM_TRANSACTION_KIND,
    ];
    gradient_util::telemetry::STATS
        .snapshot()
        .into_iter()
        .filter(|(key, _)| {
            key.metric == gradient_util::telemetry::metric::GRAPH_TRANSACTION_RETRIES
                && kinds.contains(&key.label.as_str())
        })
        .map(|(_, agg)| agg.count)
        .sum()
}

type BuildCounters = (BuildStatus, bool, i32, i32, bool);

async fn build_counters(case: &Case) -> BTreeMap<String, BuildCounters> {
    shared_builds_by_hash(case)
        .await
        .into_iter()
        .map(|(hash, build)| {
            (
                hash,
                (
                    build.status,
                    build.wanted,
                    build.blocking_deps,
                    build.missing_runtime_deps,
                    build.fetchable,
                ),
            )
        })
        .collect()
}

async fn layered_graph_built(record_beside_builds: bool) -> BTreeMap<String, BuildCounters> {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    RECORD_ROW_BUDGET_OVERRIDE.set(Some(25));
    if record_beside_builds {
        tokio::join!(
            record_and_probe_every_layer(&case, e1),
            build_every_queued_build(&case)
        );
    } else {
        record_and_probe_every_layer(&case, e1).await;
        build_every_queued_build(&case).await;
    }
    RECORD_ROW_BUDGET_OVERRIDE.set(None);
    let counters = build_counters(&case).await;
    case.zero_drift("after every build").await;
    case.finish().await;
    counters
}

#[tokio::test]
async fn w_two_writers_on_one_graph_end_like_one_writer() {
    let recorded_first = layered_graph_built(false).await;
    let retries = graph_transaction_retries();

    let recorded_beside_builds = layered_graph_built(true).await;

    assert_eq!(recorded_beside_builds, recorded_first);
    assert_eq!(
        graph_transaction_retries(),
        retries,
        "graph transactions retried"
    );
}

#[tokio::test]
async fn w_a_recheck_of_an_unwanted_skipped_build_does_not_walk_below_it() {
    let case = Case::start(
        shape()
            .derivation(D)
            .inputs_recorded()
            .probed()
            .output(D_OUT)
            .build_status(BuildStatus::Skipped)
            .depends_on(X)
            .derivation(X)
            .inputs_recorded()
            .probed()
            .output(X_OUT)
            .build_status(BuildStatus::Skipped),
    )
    .await;
    case.override_sb(X, |build| build.wanted = true).await;
    let skipped = vec![case.db.id_of(D).await];

    let after_limit = compute_builds_needed_again(&case.ctx, None, skipped).await;

    assert!(after_limit.is_empty(), "{after_limit:?}");
    assert!(!case.sb(D).await.wanted, "sb(D) wanted");
    assert!(case.sb(X).await.wanted, "sb(X) wanted");
    case.override_sb(X, |build| build.wanted = false).await;
    case.finish().await;
}

#[tokio::test]
async fn w_a_build_skipped_beside_a_new_wanted_parent_is_wanted_again() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let first = case
        .tasked(
            e1,
            vec![
                with_attr(with_output(drv(A1, &[D, X]), A1_OUT), "pkg.a1"),
                with_output(drv(D, &[]), D_OUT),
                with_output(drv(X, &[]), X_OUT),
            ],
        )
        .await;
    case.walk(first).await;
    case.upstream_probed(&[A1]).await;
    case.override_sb(X, |build| build.status = BuildStatus::Building)
        .await;
    let second = case
        .tasked(
            e1,
            vec![with_attr(with_output(drv(A2, &[D]), A2_OUT), "pkg.a2")],
        )
        .await;
    let failure_of_x = Transition::BuildFailed {
        shared_build: case.sb(X).await.id,
        error: format!("the build of {X} failed"),
        log_banner: String::new(),
        kind: BuildFailureKind::Permanent,
        missing_paths: Vec::new(),
        dispatch_that_reported_failure: None,
    };
    let release = pause_before_commit("record");

    let recorded = ask(&case, |reply| GraphMsg::Record(second, reply));
    until_paused().await;
    let failed = ask(&case, |reply| GraphMsg::Transition(failure_of_x, reply));
    answer_while_paused(failed, "the failure of X").await;
    assert_eq!(
        case.status(A1).await,
        BuildStatus::DependencyFailed,
        "sb(A1)"
    );
    assert_eq!(
        case.status(D).await,
        BuildStatus::Skipped,
        "sb(D) before the release"
    );
    release.notify_one();
    answer(recorded, "the batch").await;
    let collected = ask(&case, |reply| {
        GraphMsg::Gc(
            GcRequest::OrphanObjects {
                object_storage_keys: Vec::new(),
            },
            reply,
        )
    });
    answer(collected, "the garbage collection").await;

    let d = case.sb(D).await;
    assert!(
        d.wanted && matches!(d.status, BuildStatus::Created | BuildStatus::Queued),
        "sb(D) is {:?} with wanted {}",
        d.status,
        d.wanted
    );
    case.finish().await;
}

#[tokio::test]
async fn a_claim_commits_while_the_graph_writer_holds_an_open_transaction() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1)).await;
    let claim = case.make_build_claim(e1, B, None).await;
    let ready = Transition::Ready {
        shared_builds: case.sb_ids(&[A]).await,
        closure_sizes: Vec::new(),
    };
    let release = pause_before_commit("transition");

    let stamped = ask(&case, |reply| GraphMsg::Transition(ready, reply));
    until_paused().await;
    let claimed = tokio::time::timeout(REPLY_WAIT, case.claim_builds(vec![claim]))
        .await
        .expect("the claim commits while the graph writer is busy");
    release.notify_one();
    answer(stamped, "the ready stamp").await;

    assert_eq!(claimed, [BuildClaimResult::Claimed]);
    assert_eq!(case.status(B).await, BuildStatus::Building, "sb(B)");
    assert!(case.sb(A).await.ready_at.is_some(), "sb(A).ready_at set");
    case.finish().await;
}

async fn permanent_failure_of(case: &Case, path: &str) -> Transition {
    Transition::BuildFailed {
        shared_build: case.sb(path).await.id,
        error: format!("the build of {path} failed"),
        log_banner: String::new(),
        kind: BuildFailureKind::Permanent,
        missing_paths: Vec::new(),
        dispatch_that_reported_failure: None,
    }
}

async fn until_both_writers_are_idle(case: &Case) {
    let collected = ask(case, |reply| {
        GraphMsg::Gc(
            GcRequest::OrphanObjects {
                object_storage_keys: Vec::new(),
            },
            reply,
        )
    });
    answer(collected, "the garbage collection").await;
}

async fn build_below_a_skipped_build_is_wanted_by_a_new_parent(b_runs: bool) {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(shape().evaluation(e1).evaluation(e2)).await;
    let first = case
        .tasked(
            e1,
            vec![
                with_attr(with_output(drv(A1, &[D, X]), A1_OUT), "pkg.a1"),
                with_output(drv(D, &[B]), D_OUT),
                with_output(drv(B, &[]), B_OUT),
                with_output(drv(X, &[]), X_OUT),
            ],
        )
        .await;
    case.walk(first).await;
    case.upstream_probed(&[A1, D, B, X]).await;
    case.override_sb(X, |build| build.status = BuildStatus::Building)
        .await;
    if b_runs {
        case.override_sb(B, |build| build.status = BuildStatus::Building)
            .await;
    }
    let second = case
        .tasked(
            e2,
            vec![with_attr(with_output(drv(A2, &[B]), A2_OUT), "pkg.a2")],
        )
        .await;
    let failure_of_x = permanent_failure_of(&case, X).await;
    let release = pause_before_commit("record");

    let recorded = ask(&case, |reply| GraphMsg::Record(second, reply));
    until_paused().await;
    let failed = ask(&case, |reply| GraphMsg::Transition(failure_of_x, reply));
    answer_while_paused(failed, "the failure of X").await;
    assert!(!case.sb(B).await.wanted, "sb(B) wanted before the release");
    release.notify_one();
    answer(recorded, "the batch").await;
    until_both_writers_are_idle(&case).await;
    let wanted_after_recheck = case.sb(B).await.wanted;
    if b_runs {
        case.build_failed(B, BuildFailureKind::Transient, &[]).await;
        case.advance_clock(B).await;
        case.requeue().await;
    }

    let b = case.sb(B).await;
    assert_eq!(
        (wanted_after_recheck, b.wanted, b.status),
        (true, true, BuildStatus::Created),
        "sb(B) wanted after the recheck, wanted and status after the retry"
    );
    case.stream_completed(e2).await;
    case.finish().await;
}

#[tokio::test]
async fn w_a_running_build_below_a_skipped_build_is_wanted_by_a_new_parent() {
    build_below_a_skipped_build_is_wanted_by_a_new_parent(true).await;
}

#[tokio::test]
async fn w_a_waiting_build_below_a_skipped_build_is_wanted_by_a_new_parent() {
    build_below_a_skipped_build_is_wanted_by_a_new_parent(false).await;
}

#[tokio::test]
async fn a_build_failing_during_open_parent_transaction_makes_evaluation_failed_with_exact_counters()
 {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(shape().evaluation(e1).evaluation(e2)).await;
    let first = case
        .tasked(
            e1,
            vec![
                with_attr(with_output(drv(A1, &[B]), A1_OUT), "pkg.a1"),
                with_output(drv(B, &[]), B_OUT),
            ],
        )
        .await;
    case.walk(first).await;
    case.upstream_probed(&[A1, B]).await;
    case.override_sb(B, |build| build.status = BuildStatus::Building)
        .await;
    let second = case
        .tasked(
            e2,
            vec![with_attr(with_output(drv(A2, &[B]), A2_OUT), "pkg.a2")],
        )
        .await;
    let failure_of_b = permanent_failure_of(&case, B).await;
    let release = pause_before_commit("record");

    let recorded = ask(&case, |reply| GraphMsg::Record(second, reply));
    until_paused().await;
    let mut failed = ask(&case, |reply| GraphMsg::Transition(failure_of_b, reply));
    assert!(still_open(&mut failed).await, "the failure of B is open");
    release.notify_one();
    answer(recorded, "the batch").await;
    answer(failed, "the failure of B").await;
    case.stream_completed(e2).await;

    case.upstream_probed(&[A2, B]).await;
    case.override_sb(B, |build| build.status = BuildStatus::Building)
        .await;
    case.build_failed(B, BuildFailureKind::Permanent, &[]).await;
    assert_eq!(
        (case.counters(e2).await, case.evaluation_status(e2).await),
        ([2, 0, 2, 0, 0], EvaluationStatus::Failed),
        "counters(E2) and evaluation(E2).status"
    );
    case.finish().await;
}

fn a_above_running_b(evaluation: EvaluationId) -> Shape {
    shape()
        .evaluation(evaluation)
        .derivation(A)
        .inputs_recorded()
        .entry_point("pkg.a")
        .job()
        .probed()
        .drv_cached()
        .output(A_OUT)
        .depends_on(B)
        .derivation(B)
        .inputs_recorded()
        .job()
        .probed()
        .drv_cached()
        .output(B_OUT)
        .build_status(BuildStatus::Building)
}

#[tokio::test]
async fn w_a_running_build_of_an_aborted_evaluation_is_wanted_by_a_retried_parent() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        a_above_running_b(e1)
            .evaluation(e2)
            .derivation(B)
            .job()
            .derivation(P)
            .inputs_recorded()
            .entry_point("pkg.p")
            .job()
            .probed()
            .drv_cached()
            .output(P_OUT)
            .depends_on(B)
            .build_status(BuildStatus::FailedPermanent),
    )
    .await;
    case.set_evaluation_status(e1, EvaluationStatus::Aborted)
        .await;
    let probed = case.ids(&[P]).await.into_iter().collect();
    let retry_of_p = Transition::RetryBuild {
        evaluation: e2,
        shared_build: case.sb(P).await.id,
    };
    let release = pause_before_commit("transition");

    let aborted = ask(&case, |reply| GraphMsg::Transition(abort_of(e1), reply));
    until_paused().await;
    let retried = ask(&case, |reply| GraphMsg::Transition(retry_of_p, reply));
    answer_while_paused(retried, "the retry of P").await;
    case.run_in_transaction_with_limits(
        GraphWriterTransactionLimits::for_message_kind("commit_nar"),
        |scoped| {
            let probed: &Vec<DerivationId> = &probed;
            async move { crate::record::mark_probed(&scoped, probed).await }
        },
    )
    .await
    .expect("the probe answer of P commits");
    release.notify_one();
    answer(aborted, "the abort").await;
    until_both_writers_are_idle(&case).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.wanted),
        (BuildStatus::Building, true),
        "sb(B) status, wanted"
    );
    case.finish().await;
}

async fn builds_for_the_other_writer<T, F, Fut>(case: &Case, work: F) -> Vec<DerivationId>
where
    F: Fn(gradient_db::DbContext) -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    let (graph_writer, record_writer) = gradient_db::context::UnneededBuilds::new_writer_pair();
    let mut ctx = case.ctx.clone();
    ctx.memory.builds_to_recheck = graph_writer;
    let _record_writer_transaction = record_writer.start_transaction();
    transact(
        &ctx,
        GraphWriterTransactionLimits::for_message_kind("transition"),
        work,
    )
    .await
    .expect("the transaction commits");
    ctx.memory.builds_to_recheck.take_committed()
}

async fn assert_running_b_is_for_the_other_writer(case: &Case, handed_over: &[DerivationId]) {
    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.wanted),
        (BuildStatus::Building, false),
        "sb(B) status, wanted"
    );
    assert!(handed_over.contains(&b.derivation), "{handed_over:?}");
}

#[tokio::test]
async fn an_abort_hands_a_running_build_without_need_to_the_other_writer() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(a_above_running_b(e1).evaluation(e2).derivation(B).job()).await;
    case.set_evaluation_status(e1, EvaluationStatus::Aborted)
        .await;

    let handed_over = builds_for_the_other_writer(&case, |scoped| async move {
        crate::transition::apply(&scoped, abort_of(e1)).await
    })
    .await;

    assert_running_b_is_for_the_other_writer(&case, &handed_over).await;
    case.finish().await;
}

#[tokio::test]
async fn an_aborted_parent_build_hands_a_running_dependency_to_the_other_writer() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(a_above_running_b(e1)).await;
    let shared_build = case.sb(A).await.id;

    let handed_over = builds_for_the_other_writer(&case, |scoped| async move {
        crate::transition::apply(
            &scoped,
            Transition::AbortBuild {
                evaluation: e1,
                shared_build,
            },
        )
        .await
    })
    .await;

    assert_running_b_is_for_the_other_writer(&case, &handed_over).await;
    case.finish().await;
}

#[tokio::test]
async fn evaluation_gc_hands_a_running_build_without_need_to_the_other_writer() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(a_above_running_b(e1).evaluation_status(EvaluationStatus::Failed)).await;

    let handed_over = builds_for_the_other_writer(&case, |scoped| async move {
        crate::gc::apply(&scoped, GcRequest::Evaluations { ids: vec![e1] }).await
    })
    .await;

    assert_running_b_is_for_the_other_writer(&case, &handed_over).await;
    case.finish().await;
}

#[tokio::test]
async fn a_demotion_hands_a_running_dependency_to_the_other_writer() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(a_above_running_b(e1).cached_output(A)).await;
    case.report_missing_nar_of_every_content_variant(&A[..32])
        .await;
    assert!(case.sb(B).await.wanted, "sb(B) wanted before the demotion");
    let content_variant = case.content_variant_ids(A_OUT).await[0];

    let handed_over = builds_for_the_other_writer(&case, |scoped| async move {
        crate::demote::apply(
            &scoped,
            Demotion::MissingNarOfContentVariant { content_variant },
            false,
        )
        .await
    })
    .await;

    assert_running_b_is_for_the_other_writer(&case, &handed_over).await;
    case.finish().await;
}

#[tokio::test]
async fn an_upstream_hit_hands_a_running_dependency_to_the_other_writer() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(a_above_running_b(e1)).await;
    let hits = HashMap::from([(A_OUT.to_owned(), narinfo(&[]))]);

    let handed_over = builds_for_the_other_writer(&case, |scoped| {
        let hits = &hits;
        async move { crate::record::apply_upstream_hits(&scoped, hits).await }
    })
    .await;

    assert_running_b_is_for_the_other_writer(&case, &handed_over).await;
    case.finish().await;
}

#[tokio::test]
async fn a_recount_hands_a_running_build_without_need_to_the_other_writer() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .derivation(B)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .build_status(BuildStatus::Building),
    )
    .await;
    case.override_sb(B, |build| build.wanted = true).await;

    let handed_over = builds_for_the_other_writer(&case, |scoped| async move {
        crate::transition::apply(
            &scoped,
            Transition::RunConsistencyCheckStep {
                step: BuildGraphConsistencyCheckStep::RecountWanted,
                progress: ConsistencyCheckRepairScopeChunkProgress::default(),
            },
        )
        .await
    })
    .await;

    assert_running_b_is_for_the_other_writer(&case, &handed_over).await;
    case.finish().await;
}

#[tokio::test]
async fn the_other_writer_gets_only_the_builds_that_lost_need() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let shared: Vec<String> = (0..50).map(|index| layer_path(0, index)).collect();
    let mut inputs_of_a1: Vec<&str> = shared.iter().map(String::as_str).collect();
    let mut derivations: Vec<DiscoveredDerivation> =
        (0..50).map(|index| layer_derivation(0, index)).collect();
    derivations.push(with_attr(
        with_output(drv(A2, &inputs_of_a1), A2_OUT),
        "pkg.a2",
    ));
    inputs_of_a1.extend([B, X]);
    derivations.push(with_attr(
        with_output(drv(A1, &inputs_of_a1), A1_OUT),
        "pkg.a1",
    ));
    derivations.push(with_output(drv(B, &[]), B_OUT));
    derivations.push(with_output(drv(X, &[]), X_OUT));
    let walk = case.tasked(e1, derivations).await;
    case.walk(walk).await;
    case.upstream_probed(&[A1, A2]).await;
    for path in [B, X] {
        case.override_sb(path, |build| build.status = BuildStatus::Building)
            .await;
    }
    let failure_of_x = permanent_failure_of(&case, X).await;

    let handed_over = builds_for_the_other_writer(&case, |scoped| {
        let failure_of_x = failure_of_x.clone();
        async move { crate::transition::apply(&scoped, failure_of_x).await }
    })
    .await;

    assert_running_b_is_for_the_other_writer(&case, &handed_over).await;
    assert_eq!(
        handed_over,
        Vec::from_iter(BTreeSet::from_iter(case.ids(&[A1, B]).await)),
        "only the failed parent and its running dependency lost need"
    );
    case.finish().await;
}
