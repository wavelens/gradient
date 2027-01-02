/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::Duration;

use gradient_db::status::build_change;
use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{CacheId, DispatchedJobId, EvaluationId};
use gradient_entity::transition::Transition;
use gradient_fixtures::shape::{Shape, shape};
use gradient_graph::{NarCommit, NarCommitContent};
use gradient_types::CDerivationBuild;
use gradient_wire::types::{BuildFailureKind, JobKind};
use sea_orm::{ColumnTrait as _, QueryFilter as _};

use super::{
    A, A_OUT, B, B_OUT, C, C_OUT, CaseShapes, D, D_OUT, N, N_OUT, P, P_OUT, S, S_OUT,
    SchedulerCase, attr_of, build_output, failure, output_nar, store_path, w_all,
};
use crate::actor::{HIGHER_SCORE_REASON, INSUFFICIENT_CAPACITY_REASON, SchedulerMsg};

const W1: &str = "w1";
const W2: &str = "w2";
pub(super) const CHAIN: [(&str, &str); 6] = [
    (A, A_OUT),
    (B, B_OUT),
    (C, C_OUT),
    (D, D_OUT),
    (N, N_OUT),
    (P, P_OUT),
];

fn chain_shape(evaluation: EvaluationId) -> Shape {
    insert_derivation_chain(evaluation, &CHAIN)
}

pub(super) fn insert_derivation_chain(evaluation: EvaluationId, chain: &[(&str, &str)]) -> Shape {
    let mut shape = shape()
        .evaluation(evaluation)
        .evaluation_status(EvaluationStatus::Building)
        .worker_registration(W1);
    for (position, (path, out)) in chain.iter().enumerate() {
        shape = shape
            .derivation(path)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .job()
            .output(out);
        shape = match position.checked_sub(1) {
            Some(input) => shape.depends_on(chain[input].0),
            None => shape.build_status(BuildStatus::Queued),
        };
    }
    let (last, _) = chain[chain.len() - 1];
    shape.entry_point(&attr_of(last))
}

async fn start_first_build(case: &SchedulerCase, worker: &str, slots: u32) -> DispatchedJobId {
    case.admit_startable_moves().await;
    let claimed = case.job_limit(worker, JobKind::Build, slots).await;
    assert_eq!(claimed[0].job_id(), case.key(A).await);
    case.report_building(worker, claimed[0].job_id()).await;
    claimed[0].assignment_id()
}

pub(super) async fn report_output(case: &SchedulerCase, worker: &str, path: &str, out: &str) {
    let key = case.key(path).await;
    case.report_build_output(worker, &key, vec![build_output(path, out)], false, None)
        .await;
}

pub(super) async fn commit_and_complete(
    case: &SchedulerCase,
    worker: &str,
    (path, out): (&str, &str),
    assignment: DispatchedJobId,
) {
    case.commit_nar(output_nar(path, out)).await;
    let key = case.key(path).await;
    case.complete(worker, &key, assignment, Vec::new(), 5).await;
    case.admit_startable_moves().await;
    case.process_queued_dispatch(worker).await;
}

pub(super) async fn waits(case: &SchedulerCase, worker: &str, path: &str) -> Option<bool> {
    let key = case.key(path).await;
    case.job_waits_for_input_commit(worker, &key).await
}

pub(super) async fn wait_until_assigned(case: &SchedulerCase, worker: &str, path: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while waits(case, worker, path).await.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{path} is not assigned to {worker} in advance"));
}

pub(super) async fn chain_with_four_builds_assigned_in_advance(
    slots: u32,
) -> (SchedulerCase, DispatchedJobId) {
    start_case_with_four_builds_ahead(chain_shape(EvaluationId::now_v7()), slots).await
}

pub(super) async fn start_case_with_four_builds_ahead(
    shape: Shape,
    slots: u32,
) -> (SchedulerCase, DispatchedJobId) {
    let case = SchedulerCase::start(shape).await;
    super::claims::send_three_core_averages(&case).await;
    case.connect(W1, w_all().slots(slots).cpus(8)).await;
    let first = start_first_build(&case, W1, slots).await;
    report_output(&case, W1, A, A_OUT).await;
    wait_until_assigned(&case, W1, N).await;
    (case, first)
}

pub(super) async fn assert_not_started(case: &SchedulerCase, paths: &[&str]) {
    for path in paths {
        let build = case.sb(path).await;
        assert_eq!((build.status, build.attempt), (BuildStatus::Created, 0));
        assert_eq!(case.dispatched_jobs_of(path).await, vec![], "{path}");
        assert_eq!(waits(case, W1, path).await, None, "{path}");
    }
}

#[tokio::test]
async fn four_builds_are_assigned_in_advance_and_only_the_next_one_uses_the_slot() {
    let (case, first) = chain_with_four_builds_assigned_in_advance(1).await;

    assert_eq!(waits(&case, W1, B).await, Some(false), "B builds");
    for path in [C, D, N] {
        assert_eq!(waits(&case, W1, path).await, Some(true), "{path}");
    }
    assert_eq!(waits(&case, W1, P).await, None, "the limit is four builds");
    for path in [B, C, D, N] {
        assert_eq!(case.sb(path).await.status, BuildStatus::Created);
        assert_eq!(case.dispatched_jobs_of(path).await, vec![]);
    }
    let sent = case.process_queued_dispatch(W1).await;
    let b = &sent[0];
    assert_eq!(b.job_id(), case.key(B).await);
    assert_eq!(b.uncommitted_input_paths(), [store_path(A_OUT, "a")]);
    case.check("after the first output").await;

    assert!(
        case.scheduler
            .build_ended_before_commit(W1, b.job_id(), b.assignment_id(), true)
            .await
    );
    assert_eq!(waits(&case, W1, C).await, Some(false), "C builds next");
    assert_eq!(waits(&case, W1, D).await, Some(true));

    commit_and_complete(&case, W1, CHAIN[0], first).await;
    let committed = case.last_inputs_committed(W1).await.expect("B continues");
    assert_eq!(committed.job_id, b.job_id());
    assert_eq!(committed.paths, vec![store_path(A_OUT, "a")]);
    assert_eq!(case.dispatched_jobs_of(B).await.len(), 1);
    assert_eq!(case.sb(C).await.status, BuildStatus::Created);
    assert!(
        !case
            .scheduler
            .build_ended_before_commit(W1, b.job_id(), b.assignment_id(), true)
            .await,
        "the normal stage report applies after the commit"
    );

    case.report_building(W1, b.job_id()).await;
    report_output(&case, W1, B, B_OUT).await;
    commit_and_complete(&case, W1, CHAIN[1], b.assignment_id()).await;
    assert_eq!(case.dispatched_jobs_of(C).await.len(), 1);
    case.check("after the second commit").await;
    case.finish().await;
}

#[tokio::test]
async fn finished_early_builds_bring_the_next_step_before_anything_is_stored() {
    let (case, _) = chain_with_four_builds_assigned_in_advance(1).await;
    let sent = case.process_queued_dispatch(W1).await;

    for step in &sent[..2] {
        assert_eq!(waits(&case, W1, P).await, None);
        case.scheduler
            .build_ended_before_commit(W1, step.job_id(), step.assignment_id(), true)
            .await;
    }

    wait_until_assigned(&case, W1, P).await;
    assert_eq!(case.sb(A).await.status, BuildStatus::Building);
    for path in [B, C, D, N, P] {
        assert_eq!(case.sb(path).await.status, BuildStatus::Created);
        assert_eq!(case.dispatched_jobs_of(path).await, vec![]);
    }
    let sent = case.process_queued_dispatch(W1).await;
    assert_eq!(sent.len(), 1, "only P is sent");
    assert_eq!(sent[0].uncommitted_input_paths(), [store_path(N_OUT, "n")]);
    case.check("after the second early build").await;
    case.finish().await;
}

#[tokio::test]
async fn a_failed_early_build_brings_no_further_step() {
    let (case, _) = chain_with_four_builds_assigned_in_advance(1).await;
    let sent = case.process_queued_dispatch(W1).await;

    for (step, succeeded) in [(&sent[0], true), (&sent[1], false)] {
        case.scheduler
            .build_ended_before_commit(W1, step.job_id(), step.assignment_id(), succeeded)
            .await;
    }

    case.settled().await;
    assert_not_started(&case, &[P]).await;
    case.finish().await;
}

#[tokio::test]
async fn step_assigned_only_direct_input_paths() {
    let (case, _) = chain_with_four_builds_assigned_in_advance(1).await;

    let sent = case.process_queued_dispatch(W1).await;

    assert_eq!(sent.len(), 4);
    for (step, (out, name)) in
        sent.iter()
            .zip([(A_OUT, "a"), (B_OUT, "b"), (C_OUT, "c"), (D_OUT, "d")])
    {
        assert_eq!(step.uncommitted_input_paths(), [store_path(out, name)]);
    }
    case.finish().await;
}

#[tokio::test]
async fn no_assigned_build_downloads_user_uploaded_outputs() {
    let mut shape = chain_shape(EvaluationId::now_v7())
        .evaluation(EvaluationId::now_v7())
        .into_cache(CacheId::now_v7())
        .cached_path(B_OUT, "b")
        .mark_uploaded_by_user();
    for (input, (out, name)) in [((B_OUT, "b"), (C_OUT, "c")), ((C_OUT, "c"), (D_OUT, "d"))] {
        shape = shape
            .cached_path(out, name)
            .references(&[input])
            .mark_uploaded_by_user();
    }
    let case = SchedulerCase::start(shape).await;
    super::claims::send_three_core_averages(&case).await;
    case.connect(W1, w_all().slots(1).cpus(8)).await;
    start_first_build(&case, W1, 1).await;
    report_output(&case, W1, A, A_OUT).await;
    wait_until_assigned(&case, W1, N).await;
    case.install_worker_local_store_bloom_filter(W1, &["0".repeat(32).as_str()])
        .await;

    let sent = case.process_queued_dispatch(W1).await;

    assert_eq!(sent.len(), 4, "B, C, D and N");
    for step in &sent {
        let downloads: Vec<&str> = step
            .input_closure_rows
            .iter()
            .filter(|row| row.derivation.is_none())
            .map(|row| row.hash.as_str())
            .collect();
        assert!(
            [A_OUT, B_OUT, C_OUT, D_OUT]
                .iter()
                .all(|out| !downloads.contains(out)),
            "{} downloads {downloads:?}",
            step.job_id()
        );
    }
    case.finish().await;
}

#[tokio::test]
async fn a_build_with_a_higher_score_takes_the_slot_of_the_next_step() {
    let evaluation = EvaluationId::now_v7();
    let shape = chain_shape(evaluation).one(EvaluationId::now_v7(), S, S_OUT);
    let case = SchedulerCase::start(shape).await;
    case.connect(W1, w_all()).await;
    case.prioritize_build(A).await;
    case.admit_startable_moves().await;
    let claimed = case.job_limit(W1, JobKind::Build, 1).await;
    assert_eq!(claimed[0].job_id(), case.key(A).await);
    let first = claimed[0].assignment_id();
    case.report_building(W1, claimed[0].job_id()).await;
    case.prioritize_build(S).await;

    report_output(&case, W1, A, A_OUT).await;

    assert_not_started(&case, &[B, C, D, N]).await;
    commit_and_complete(&case, W1, CHAIN[0], first).await;
    assert_eq!(case.dispatched_jobs_of(S).await.len(), 1, "S builds next");
    assert!(case.pending(&case.key(B).await).await, "B queues normally");
    case.check("after the commit").await;
    case.finish().await;
}

#[tokio::test]
async fn a_waiting_build_with_a_lower_score_leaves_the_slot_to_the_next_step() {
    let (case, _) = chain_with_four_builds_assigned_in_advance(1).await;
    case.seed(shape().one(EvaluationId::now_v7(), S, S_OUT))
        .await;
    case.admit_startable_moves().await;
    assert!(case.pending(&case.key(S).await).await, "S waits");
    let b = case.process_queued_dispatch(W1).await.remove(0);

    case.scheduler
        .build_ended_before_commit(W1, b.job_id(), b.assignment_id(), true)
        .await;

    assert_eq!(waits(&case, W1, C).await, Some(false), "C builds next");
    assert!(case.pending(&case.key(S).await).await, "S still waits");
    case.finish().await;
}

#[tokio::test]
async fn a_started_build_keeps_its_slot_when_a_higher_score_build_enters_the_queue() {
    let (case, _) = chain_with_four_builds_assigned_in_advance(1).await;
    case.seed(shape().one(EvaluationId::now_v7(), S, S_OUT))
        .await;
    case.prioritize_build(S).await;
    case.admit_startable_moves().await;
    let b = case.process_queued_dispatch(W1).await.remove(0);

    case.scheduler
        .build_ended_before_commit(W1, b.job_id(), b.assignment_id(), true)
        .await;

    assert_eq!(waits(&case, W1, C).await, Some(false), "C already builds");
    assert_not_started(&case, &[D, N]).await;
    let d = case.key(D).await;
    let withdrawn = case.withdrawn_waiting_jobs(W1).await;
    assert_eq!(withdrawn[0], (d, HIGHER_SCORE_REASON.to_owned()));
    assert_eq!(withdrawn.len(), 2, "{withdrawn:?}");
    case.finish().await;
}

#[tokio::test]
async fn only_one_sibling_build_assigned_in_advance_and_none_withdrawn_when_input_ends() {
    let mut shape = shape()
        .evaluation(EvaluationId::now_v7())
        .evaluation_status(EvaluationStatus::Building);
    for (path, out) in [(A, A_OUT), (S, S_OUT), (B, B_OUT), (C, C_OUT), (D, D_OUT)] {
        shape = shape
            .derivation(path)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .job()
            .output(out);
        shape = if [A, S].contains(&path) {
            shape.build_status(BuildStatus::Queued)
        } else {
            shape
                .depends_on(A)
                .depends_on(S)
                .entry_point(&attr_of(path))
        };
    }
    let case = SchedulerCase::start(shape).await;
    case.connect(W1, w_all().slots(2)).await;
    case.admit_startable_moves().await;
    for build in case.job_limit(W1, JobKind::Build, 2).await {
        case.report_building(W1, build.job_id()).await;
    }

    report_output(&case, W1, A, A_OUT).await;
    case.settled().await;
    let mut assigned = Vec::new();
    for path in [B, C, D] {
        assigned.extend(waits(&case, W1, path).await);
    }
    assert_eq!(assigned, [true], "S passes on one build slot");

    report_output(&case, W1, S, S_OUT).await;
    case.settled().await;
    assert_eq!(case.withdrawn_waiting_jobs(W1).await, vec![]);
    case.finish().await;
}

#[tokio::test]
async fn a_worker_that_lowers_its_build_limit_gets_no_next_step() {
    let (case, _) = chain_with_four_builds_assigned_in_advance(1).await;
    let b = case.process_queued_dispatch(W1).await.remove(0);
    case.job_limit(W1, JobKind::Build, 0).await;

    case.scheduler
        .build_ended_before_commit(W1, b.job_id(), b.assignment_id(), true)
        .await;

    let c = case.key(C).await;
    assert_not_started(&case, &[C, D, N]).await;
    assert!(
        case.withdrawn_waiting_jobs(W1)
            .await
            .contains(&(c, INSUFFICIENT_CAPACITY_REASON.to_owned()))
    );
    case.finish().await;
}

#[tokio::test]
async fn a_failed_early_build_starts_no_later_step_and_fails_after_the_commit() {
    let (case, first) = chain_with_four_builds_assigned_in_advance(1).await;
    let b = case.process_queued_dispatch(W1).await.remove(0);
    assert_eq!(case.pool_reserved_cores(W1).await, 3, "B builds");

    assert!(
        case.scheduler
            .build_ended_before_commit(W1, b.job_id(), b.assignment_id(), false)
            .await
    );

    assert_eq!(waits(&case, W1, C).await, Some(true), "C never builds");
    assert_eq!(case.pool_reserved_cores(W1).await, 0);
    assert_eq!(case.sb(B).await.status, BuildStatus::Created);

    commit_and_complete(&case, W1, CHAIN[0], first).await;
    let committed = case.last_inputs_committed(W1).await.expect("B continues");
    assert_eq!(committed.job_id, b.job_id());
    case.report_building(W1, b.job_id()).await;
    case.fail(
        W1,
        b.job_id(),
        b.assignment_id(),
        failure(BuildFailureKind::Permanent),
    )
    .await;
    assert_eq!(case.sb(B).await.status, BuildStatus::FailedPermanent);
    for path in [C, D, N] {
        assert_eq!(waits(&case, W1, path).await, None, "{path}");
    }
    case.check("after the failure").await;
    case.finish().await;
}

#[tokio::test]
async fn a_draining_worker_gets_no_later_steps() {
    let case = SchedulerCase::start(chain_shape(EvaluationId::now_v7())).await;
    case.connect(W1, w_all().slots(2)).await;
    start_first_build(&case, W1, 2).await;
    case.connect(W2, w_all().slots(2)).await;
    case.job_limit(W2, JobKind::Build, 2).await;
    case.draining(W1).await;

    report_output(&case, W1, A, A_OUT).await;

    wait_until_assigned(&case, W2, B).await;
    assert_not_started(&case, &[B, C, D, N, P]).await;
    assert_eq!(case.withdrawn_waiting_jobs(W1).await, vec![]);
    case.finish().await;
}

#[tokio::test]
async fn a_draining_worker_gets_no_build_that_waits_for_its_later_steps() {
    for draining in [false, true] {
        let shape = chain_shape(EvaluationId::now_v7())
            .depends_on(S)
            .derivation(S)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .job()
            .output(S_OUT)
            .build_status(BuildStatus::Queued);
        let case = SchedulerCase::start(shape).await;
        case.connect(W1, w_all().slots(3)).await;
        case.admit_startable_moves().await;
        let claimed = case.job_limit(W1, JobKind::Build, 3).await;
        assert_eq!(claimed.len(), 2, "A and S");
        for build in &claimed {
            case.report_building(W1, build.job_id()).await;
        }
        report_output(&case, W1, A, A_OUT).await;
        wait_until_assigned(&case, W1, N).await;
        if draining {
            case.draining(W1).await;
        }

        report_output(&case, W1, S, S_OUT).await;
        case.settled().await;

        assert_eq!(waits(&case, W1, N).await, Some(true));
        assert_eq!(waits(&case, W1, P).await, (!draining).then_some(true));
        case.finish().await;
    }
}

#[tokio::test]
async fn the_closure_size_is_stored_with_the_sizes_of_the_committed_inputs() {
    let (case, first) = chain_with_four_builds_assigned_in_advance(1).await;
    let b = case.db.id_of(B).await;
    let stored_size = async || {
        let query = format!(
            "SELECT closure_size::text FROM derivation WHERE id = '{b}' AND closure_size IS NOT NULL"
        );
        case.db.texts(&query).await
    };
    assert_eq!(stored_size().await, Vec::<String>::new());

    commit_and_complete(&case, W1, CHAIN[0], first).await;
    assert!(case.last_inputs_committed(W1).await.is_some());
    case.build_kick_pass().await;

    let nar_size = output_nar(A, A_OUT).computed_nar_size().unwrap();
    assert!(nar_size > 0);
    assert_eq!(stored_size().await, [nar_size.to_string()]);
    case.finish().await;
}

#[tokio::test]
async fn a_failed_input_withdraws_every_later_step_without_an_attempt() {
    let (case, first) = chain_with_four_builds_assigned_in_advance(2).await;

    case.fail(
        W1,
        &case.key(A).await,
        first,
        failure(BuildFailureKind::Transient),
    )
    .await;

    assert_not_started(&case, &[B, C, D, N, P]).await;
    assert_eq!(case.withdrawn_waiting_jobs(W1).await.len(), 4);
    assert_eq!(case.pool_reserved_cores(W1).await, 0);
    case.check("after the failure").await;
    case.finish().await;
}

#[tokio::test]
async fn a_lost_worker_leaves_the_later_steps_to_another_worker() {
    let (case, _) = chain_with_four_builds_assigned_in_advance(2).await;

    case.disconnect(W1).await;

    assert_not_started(&case, &[B, C, D, N, P]).await;
    case.admit_startable_moves().await;
    case.connect(W2, w_all()).await;
    let second = start_first_build(&case, W2, 1).await;
    report_output(&case, W2, A, A_OUT).await;
    wait_until_assigned(&case, W2, N).await;
    commit_and_complete(&case, W2, CHAIN[0], second).await;
    assert_eq!(case.dispatched_jobs_of(B).await.len(), 1);
    case.check("after the commit on the other worker").await;
    case.finish().await;
}

#[tokio::test]
async fn a_server_restart_keeps_the_dispatched_build_and_forgets_the_later_steps() {
    let case = SchedulerCase::start(chain_shape(EvaluationId::now_v7())).await;
    case.connect_reclaiming(W1, w_all().slots(2)).await;
    let first = start_first_build(&case, W1, 2).await;
    report_output(&case, W1, A, A_OUT).await;
    wait_until_assigned(&case, W1, N).await;
    let b = case.process_queued_dispatch(W1).await.remove(0);

    case.restart_server().await;
    case.connect_reclaiming(W1, w_all().slots(2)).await;
    let reclaimed = case.reclaim(W1, &[first, b.assignment_id()]).await;

    assert_eq!(reclaimed.reattached.len(), 1);
    assert_eq!(reclaimed.unknown, vec![(b.assignment_id(), None)]);
    assert_not_started(&case, &[B, C, D, N, P]).await;
    commit_and_complete(&case, W1, CHAIN[0], first).await;
    assert!(case.tracked(&case.key(B).await).await, "B queues normally");
    case.check("after the restart").await;
    case.finish().await;
}

#[tokio::test]
async fn a_claim_by_another_server_withdraws_the_later_steps() {
    let (case, first) = chain_with_four_builds_assigned_in_advance(1).await;
    let (a, b) = (case.key(A).await, case.key(B).await);
    case.commit_nar(output_nar(A, A_OUT)).await;
    case.complete(W1, &a, first, Vec::new(), 5).await;
    case.admit_startable_moves().await;
    let second = case.second_instance().await;
    second.connect(W2, w_all()).await;
    second.resync_startable_set().await;
    let claimed = second.request_job(W2, JobKind::Build).await;
    assert_eq!(claimed.map(|job| job.job_id().to_owned()), Some(b));

    assert!(case.last_inputs_committed(W1).await.is_none());

    assert_eq!(waits(&case, W1, B).await, None);
    assert_not_started(&case, &[C, D, N, P]).await;
    assert_eq!(case.pool_reserved_cores(W1).await, 0);
    second.check("after the claim").await;
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn an_input_committed_with_other_content_is_named_and_its_build_queues_again() {
    let (case, _) = chain_with_four_builds_assigned_in_advance(1).await;
    let b = case.key(B).await;
    case.process_queued_dispatch(W1).await;
    let other_content = NarCommit {
        content: NarCommitContent::ServerComputedNarAndCompressedFileHashesAndSizes(
            gradient_storage::compress_nar_bytes_and_verify_stream(b"content of another worker"),
        ),
        ..output_nar(A, A_OUT)
    };
    case.commit_nar(other_content).await;
    case.admit_startable_moves().await;
    let committed = case.last_inputs_committed(W1).await.expect("B is claimed");
    assert_eq!(committed.job_id, b);
    assert_eq!(committed.paths, vec![store_path(A_OUT, "a")]);

    case.reject(W1, &b).await;

    let build = case.sb(B).await;
    assert_eq!((build.status, build.attempt), (BuildStatus::Queued, 0));
    assert_not_started(&case, &[C, D, N, P]).await;
    assert!(case.dispatched_jobs_of(B).await[0].finished_at.is_some());
    case.check("after the rejection").await;
    case.finish().await;
}

fn build_with_two_inputs(evaluation: EvaluationId) -> Shape {
    let mut shape = shape()
        .evaluation(evaluation)
        .evaluation_status(EvaluationStatus::Building);
    for (path, out, inputs) in [
        (A, A_OUT, &[][..]),
        (B, B_OUT, &[A][..]),
        (C, C_OUT, &[A][..]),
        (D, D_OUT, &[B, C][..]),
    ] {
        shape = shape
            .derivation(path)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .job()
            .output(out);
        for input in inputs {
            shape = shape.depends_on(input);
        }
        if inputs.is_empty() {
            shape = shape.build_status(BuildStatus::Queued);
        }
    }
    shape.entry_point(&attr_of(D))
}

#[tokio::test]
async fn a_build_is_withdrawn_if_one_input_failed_while_the_other_still_builds() {
    let case = SchedulerCase::start(build_with_two_inputs(EvaluationId::now_v7())).await;
    case.connect(W1, w_all().slots(2)).await;
    let first = start_first_build(&case, W1, 2).await;
    report_output(&case, W1, A, A_OUT).await;
    wait_until_assigned(&case, W1, D).await;
    let set_status_of_b = async |from: &'static [BuildStatus], to: BuildStatus| {
        build_change(Transition { from, to })
            .filter(CDerivationBuild::Id.eq(case.sb(B).await.id))
            .exec(&case.scheduler.db.worker_db)
            .await
            .expect("the status changes without a message to the scheduler");
    };
    let withdraw = async || {
        crate::loops::withdraw_early_assignments(&case.scheduler)
            .await
            .expect("the check of the waiting builds succeeds");
    };
    commit_and_complete(&case, W1, CHAIN[0], first).await;
    for path in [B, C] {
        case.report_building(W1, &case.key(path).await).await;
        assert_eq!(case.sb(path).await.status, BuildStatus::Building);
    }
    withdraw().await;
    assert_eq!(waits(&case, W1, D).await, Some(true));

    set_status_of_b(&[BuildStatus::Building], BuildStatus::FailedPermanent).await;
    withdraw().await;

    assert_eq!(waits(&case, W1, D).await, None);
    assert_eq!(case.sb(C).await.status, BuildStatus::Building);
    set_status_of_b(&[BuildStatus::FailedPermanent], BuildStatus::Building).await;
    case.finish().await;
}

#[tokio::test]
async fn a_build_starts_after_both_of_its_uncommitted_inputs() {
    let case = SchedulerCase::start(build_with_two_inputs(EvaluationId::now_v7())).await;
    case.connect(W1, w_all().slots(2)).await;
    let first = start_first_build(&case, W1, 2).await;
    report_output(&case, W1, A, A_OUT).await;
    wait_until_assigned(&case, W1, D).await;
    let sent = case.process_queued_dispatch(W1).await;
    assert_eq!(sent.len(), 3, "B, C and D");
    let mut paths = sent[2].uncommitted_input_paths().to_vec();
    paths.sort_unstable();
    assert_eq!(
        paths,
        [(B_OUT, "b"), (C_OUT, "c")].map(|(out, name)| store_path(out, name))
    );
    assert_eq!(waits(&case, W1, B).await, Some(false));
    assert_eq!(waits(&case, W1, C).await, Some(false));

    for (input, waiting) in [(&sent[0], true), (&sent[1], false)] {
        assert_eq!(waits(&case, W1, D).await, Some(true));
        case.scheduler
            .build_ended_before_commit(W1, input.job_id(), input.assignment_id(), true)
            .await;
        assert_eq!(waits(&case, W1, D).await, Some(waiting));
    }

    commit_and_complete(&case, W1, CHAIN[0], first).await;
    for (input, output) in sent.iter().zip([(B, B_OUT), (C, C_OUT)]) {
        assert_eq!(case.dispatched_jobs_of(D).await, vec![]);
        case.report_building(W1, input.job_id()).await;
        report_output(&case, W1, output.0, output.1).await;
        commit_and_complete(&case, W1, output, input.assignment_id()).await;
    }
    assert_eq!(case.dispatched_jobs_of(D).await.len(), 1);
    case.check("after both commits").await;
    case.finish().await;
}

#[tokio::test]
async fn next_dependency_build_not_reserved_before_early_worker_disconnects() {
    let (case, _) = chain_with_four_builds_assigned_in_advance(1).await;
    let b = case.process_queued_dispatch(W1).await.remove(0);
    case.connect(W2, w_all().slots(1).cpus(8)).await;
    case.job_limit(W2, JobKind::Build, 1).await;
    case.job_limit(W1, JobKind::Build, 0).await;

    case.scheduler
        .build_ended_before_commit(W1, b.job_id(), b.assignment_id(), true)
        .await;
    case.settled().await;

    assert_eq!(waits(&case, W2, C).await, None);
    assert_eq!(case.pool_reserved_cores(W2).await, 0);
    case.disconnect(W1).await;
    case.settled().await;
    case.admit_startable_moves().await;
    let sent = case.process_queued_dispatch(W2).await;
    assert_eq!(sent.len(), 1, "only A is sent");
    assert_eq!(sent[0].job_id(), case.key(A).await);
    case.check("after the first worker is lost").await;
    case.finish().await;
}

#[tokio::test]
async fn assign_next_build_after_withdrawal() {
    let (case, first) = chain_with_four_builds_assigned_in_advance(1).await;
    let mut ended = None;
    for step in case.process_queued_dispatch(W1).await {
        (_, ended) = case
            .scheduler
            .call(|reply| SchedulerMsg::BuildEndedBeforeCommit {
                worker: W1.to_owned(),
                job_id: step.job_id().to_owned(),
                assignment_id: step.assignment_id(),
                succeeded: true,
                reply,
            })
            .await
            .expect("the scheduler answers");
    }
    let ended = ended.expect("N brings the next build");
    let a = case.key(A).await;
    case.fail(W1, &a, first, failure(BuildFailureKind::Transient))
        .await;
    case.settled().await;

    case.scheduler.assign_next_builds(
        W1,
        ended.derivation,
        ended.output_paths,
        ended.worker_builds,
    );
    case.settled().await;

    assert_not_started(&case, &[B, C, D, N, P]).await;
    assert_eq!(case.pool_reserved_cores(W1).await, 0);
    case.process_queued_dispatch(W1).await;
    case.backdate_shared_build(A, gradient_types::now() - chrono::Duration::hours(2))
        .await;
    assert_eq!(case.requeue_transient_retries().await, 1);
    case.admit_startable_moves().await;
    let sent = case.process_queued_dispatch(W1).await;
    assert_eq!(sent.len(), 1, "only A is sent");
    assert_eq!(sent[0].job_id(), a);
    case.check("after the second attempt starts").await;
    case.finish().await;
}
