/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::Duration;

use gradient_db::eval_shards::{self, NewShard};
use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::{self, AttemptFailureReason, AttemptOutcome};
use gradient_entity::derivation;
use gradient_entity::derivation_build;
use gradient_entity::dispatched_job::{self, DispatchedJobOutcome};
use gradient_entity::eval_cost_report;
use gradient_entity::eval_shard::{self, EvalShardState};
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_entity::evaluation_message::MessageLevel;
use gradient_entity::exec_job::{self, ExecJobStatus};
use gradient_entity::exec_job_attempt::{self, AttemptEndReason};
use gradient_entity::ids::{CacheId, DispatchedJobId, EvaluationId, ProjectId};
use gradient_entity::task_flake_input_source;
use gradient_entity::worker_connection::ConnectionCloseReason;
use gradient_entity::worker_sample::WorkerSampleState;
use gradient_fixtures::shape::{Shape, shape};
use gradient_pool::ProjectAccess;
use gradient_pool::session_port::SessionSignal;
use gradient_types::exec::ExecInventory;
use gradient_types::waiting_reason::{EvalCapability, WaitingReason};
use gradient_util::supervision::Pass;
use gradient_wire::Rejection;
use gradient_wire::types::{
    BuildFailureKind, DiscoveredDerivation, EvalMessageLevel, EvalStatsReport, FinishedShard,
    FlakeInputSourceWire, FlakeStep, Job, JobKind,
};

use super::eval_queue::{drv_file, evaluating_derivations_on, with_inline_bytes};
use super::exec::{inventory, spec, with_queued_job};
use super::inputs::SSH_REQUEST;
use super::{
    A, A_OUT, B, B_OUT, C, C_OUT, CaseShapes, D, D_OUT, N, N_OUT, SchedulerCase, Totals, ago,
    attr_of, computed_out_output_path_hash, drv, drv_path, eval_key, failure, is_recent,
    output_nar, test_derivation_store_file_name, w_all, w_build, w_eval, w_exec, w_network_build,
    w_network_eval, with_attr, with_output, x86_64_linux_vm_kind,
};
use crate::fleet_state::WorkerConnectionStateWrite;
use crate::jobs::{Assignment, RevokedJobs};
use crate::proxy_work_totals::ProxyWorkTotals;
use crate::reclaim::Reclaimed;

const W1: &str = "w1";
const W2: &str = "w2";
const W3: &str = "w3";
const W9: &str = "w9";
const PROXY: &str = "proxy";
const OTHER_PROXY: &str = "other-proxy";
const FLAKE_SOURCE: &str = "/nix/store/00000000000000000000000000000000-source";

const DEACTIVATED: &str = "project deactivated worker";
const CAPABILITY_LOST: &str = "worker lost a capability needed by this job";

fn only(projects: &[ProjectId]) -> ProjectAccess {
    ProjectAccess::OnlyListedProjects(projects.iter().copied().collect())
}

#[tokio::test]
async fn w01_connect_and_disconnect_open_and_close_connection_rows() {
    let case = SchedulerCase::start(shape()).await;
    let caps = serde_json::to_value(&w_all().caps).expect("the handshake flags as JSON");

    case.connect(W1, w_all()).await;
    let rows = case.connections(W1).await;
    let [row] = rows.as_slice() else {
        panic!("after 1: worker_connection(W1) has a single row, got {rows:?}");
    };
    assert!(is_recent(row.connected_at), "after 1: connected_at ~now");
    assert_eq!(
        (row.disconnected_at, &row.capabilities),
        (None, &caps),
        "after 1: worker_connection(W1) open with the handshake flags"
    );
    assert_eq!(case.totals().await.workers, 1, "after 1: counts().workers");
    assert_eq!(case.signals(W1), vec![], "after 1: signals(W1)");
    case.check("step 1").await;

    case.disconnect(W1).await;
    let rows = case.connections(W1).await;
    assert!(
        rows[0].disconnected_at.is_some_and(is_recent),
        "after 2: worker_connection(W1)[0].disconnected_at ~now, got {rows:?}"
    );
    assert_eq!(case.totals().await.workers, 0, "after 2: counts().workers");
    let signals = case.signals(W1);
    assert!(
        matches!(signals.as_slice(), [SessionSignal::Close { .. }]),
        "after 2: signals(W1) == [Close], got {signals:?}"
    );
    case.check("step 2").await;

    case.disconnect(W1).await;
    assert_eq!(
        case.connections(W1).await,
        rows,
        "after 3: worker_connection(W1) unchanged"
    );
    assert_eq!(case.signals(W1), vec![], "after 3: signals(W1)");
    case.check("step 3").await;

    case.connect(W1, w_all()).await;
    let rows = case.connections(W1).await;
    assert!(
        matches!(rows.as_slice(), [first, second]
            if first.disconnected_at.is_some() && second.disconnected_at.is_none()),
        "after 4: worker_connection(W1) has 2 rows, the second open, got {rows:?}"
    );
    assert_eq!(case.totals().await.workers, 1, "after 4: counts().workers");
    case.check("step 4").await;

    case.startup_recovery().await;
    let rows = case.connections(W1).await;
    assert!(
        rows.iter().all(|row| row.disconnected_at.is_some()),
        "after 5: the startup recovery closes the rows of the previous process, got {rows:?}"
    );
    case.check("step 5").await;

    case.finish().await;
}

#[tokio::test]
async fn w02_a_worker_without_a_profile_is_offered_nothing_until_it_arrives() {
    let case = SchedulerCase::start(shape().two(EvaluationId::now_v7())).await;
    case.connect(W1, w_build().without_profile()).await;
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    assert_eq!(case.signals(W1), vec![], "after 1: signals(W1)");
    case.check("step 1").await;

    let nothing = case.request_job(W1, JobKind::Build).await;
    assert!(nothing.is_none(), "after 2: result == nothing");
    assert_eq!(case.assignments_of(W1).await, vec![], "after 2: dj == []");
    case.check("step 2").await;

    case.capabilities(W1, w_all().slots(2)).await;
    case.check("step 3").await;

    let first = case.request_job(W1, JobKind::Build).await;
    let second = case.request_job(W1, JobKind::Build).await;
    let taken: Vec<String> = [first, second]
        .iter()
        .flatten()
        .map(|j| j.job_id().to_owned())
        .collect();
    assert_eq!(
        sorted(taken),
        sorted(vec![a, b]),
        "after 4: both requests give W1 a job"
    );
    let open = case
        .assignments_of(W1)
        .await
        .iter()
        .filter(|row| row.finished_at.is_none())
        .count();
    assert_eq!(open, 2, "after 4: dj has 2 open rows on W1");
    case.check("step 4").await;

    case.finish().await;
}

#[tokio::test]
async fn w03_capabilities_of_an_unknown_worker_have_no_effect() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let a = case.key(A).await;

    case.capabilities(W9, w_all()).await;
    assert_eq!(
        case.connections(W9).await,
        vec![],
        "after 1: worker_connection == []"
    );
    assert_eq!(case.totals().await.workers, 0, "after 1: counts().workers");
    assert_eq!(case.signals(W9), vec![], "after 1: signals(W9)");
    case.check("step 1").await;

    case.admit_startable_moves().await;
    assert!(case.pending(&a).await, "after 2: pending(build:A)");
    assert_eq!(case.signals(W9), vec![], "after 2: no Offers anywhere");
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn w04_a_disconnect_while_building_requeues_the_build_for_another_worker() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    let a1 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A")
        .assignment_id();
    drain_signals(&case, &[W1, W2]);
    case.check("step 1").await;

    case.report_building(W1, &a).await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 2: sb(A).status"
    );
    assert_eq!(
        case.counters(e1).await,
        [1, 1, 0, 0, 1],
        "after 2: counters(E1)"
    );
    case.check("step 2").await;

    case.disconnect(W1).await;
    let rows = case.assignments(&a).await;
    assert_eq!(
        closes(&rows),
        vec![(a1, Some(DispatchedJobOutcome::Abandoned))],
        "after 3: dj(build:A)"
    );
    assert!(
        rows[0].finished_at.is_some_and(is_recent),
        "after 3: dj(build:A) finished_at ~now"
    );
    let attempts = case.attempts(A).await;
    assert_eq!(
        verdicts(&attempts),
        vec![(
            AttemptOutcome::Aborted,
            Some(AttemptFailureReason::WorkerLost)
        )],
        "after 3: att(A)"
    );
    assert!(
        attempts[0].build_finished_at.is_some(),
        "after 3: att(A) build_finished_at set"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 3: sb(A).status"
    );
    assert_eq!(
        case.counters(e1).await,
        [1, 1, 0, 1, 0],
        "after 3: counters(E1)"
    );
    assert!(case.pending(&a).await, "after 3: pending(build:A)");
    assert_eq!(case.active(&a).await, None, "after 3: active(build:A)");
    assert!(
        case.connections(W1).await[0].disconnected_at.is_some(),
        "after 3: worker_connection(W1)[0].disconnected_at set"
    );
    let signals = case.signals(W1);
    assert!(
        matches!(signals.as_slice(), [SessionSignal::Close { .. }]),
        "after 3: signals(W1) == [Close], got {signals:?}"
    );
    assert_eq!(case.signals(W2), vec![], "after 3: signals(W2)");
    case.check("step 3").await;

    let a2 = case
        .request_job(W2, JobKind::Build)
        .await
        .expect("after 4: W2 gets build:A")
        .assignment_id();
    assert_ne!(a2, a1, "after 4: result.assignment_id == a2");
    assert_eq!(
        verdicts(&case.attempts(A).await),
        vec![
            (
                AttemptOutcome::Aborted,
                Some(AttemptFailureReason::WorkerLost)
            ),
            (AttemptOutcome::Running, None),
        ],
        "after 4: att(A)"
    );
    case.check("step 4").await;

    let before = state_of(&case, A).await;
    case.disconnect(W1).await;
    assert_eq!(state_of(&case, A).await, before, "after 5: nothing changed");
    assert_eq!(case.signals(W1), vec![], "after 5: signals(W1)");
    case.check("step 5").await;

    case.finish().await;
}

#[tokio::test]
async fn w04_a_disconnect_does_not_requeue_a_build_whose_row_another_instance_closed() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    let a1 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A")
        .assignment_id();
    case.report_building(W1, &a).await;
    let closed_elsewhere = gradient_db::scheduling::assignment_record::abandon_open_assignments(
        &case.ctx.worker_db,
        &[a1],
    )
    .await
    .expect("close a1 as another instance");
    assert_eq!(closed_elsewhere, vec![a.clone()], "after 2: a1 closed");
    let before = case.counters(e1).await;

    case.disconnect(W1).await;
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Abandoned))],
        "after 3: dj(build:A)"
    );
    assert!(
        case.attempts(A)
            .await
            .iter()
            .all(|t| t.reason != Some(AttemptFailureReason::WorkerLost)),
        "after 3: no WorkerLost verdict from this instance"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 3: sb(A).status"
    );
    assert_eq!(case.counters(e1).await, before, "after 3: counters(E1)");

    case.connect(W2, w_all()).await;
    assert!(
        case.request_job(W2, JobKind::Build).await.is_none(),
        "after 4: W2 gets nothing while the other instance owns build:A"
    );

    case.finish().await;
}

#[tokio::test]
async fn w05_a_disconnect_before_the_building_report_aborts_the_claimed_attempt() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    let a1 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A")
        .assignment_id();
    case.check("step 1").await;

    case.disconnect(W1).await;
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Abandoned))],
        "after 2: dj(build:A)"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 2: sb(A).status"
    );
    assert!(case.pending(&a).await, "after 2: pending(build:A)");
    assert_eq!(
        verdicts(&case.attempts(A).await),
        vec![(
            AttemptOutcome::Aborted,
            Some(AttemptFailureReason::WorkerLost)
        )],
        "after 2: att(A)"
    );
    case.check("step 2").await;

    let a2 = case
        .request_job(W2, JobKind::Build)
        .await
        .expect("after 3: W2 gets build:A")
        .assignment_id();
    assert_eq!(
        case.attempt_outcomes(A).await,
        vec![AttemptOutcome::Aborted, AttemptOutcome::Running],
        "after 3: att(A)"
    );
    case.check("step 3").await;

    case.report_building(W2, &a).await;
    assert_eq!(
        running(&case.attempts(A).await),
        vec![Some(a2)],
        "after 4: att(A) has a single Running row (dispatched_job a2)"
    );
    case.check("step 4").await;

    case.commit_nar(output_nar(A, A_OUT)).await;
    case.complete(W2, &a, a2, Vec::new(), 5).await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Completed,
        "after 5: sb(A).status"
    );
    let last = case.attempts(A).await.pop().expect("after 5: att(A)");
    assert_eq!(
        (last.outcome, last.dispatched_job),
        (AttemptOutcome::Built, Some(a2)),
        "after 5: att(A)[-1]"
    );
    case.check("step 5").await;

    case.finish().await;
}

#[tokio::test]
async fn w06_the_tenth_lost_worker_in_a_row_fails_the_build_and_the_evaluation() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(lost_workers(shape().chain(e1), 9)).await;
    case.connect(W1, w_all()).await;
    let b = case.key(B).await;

    case.admit_startable_moves().await;
    let assignment = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:B");
    assert_eq!(assignment.job_id(), b, "after 1: result.job_id");
    let a1 = assignment.assignment_id();
    case.check("step 1").await;

    case.report_building(W1, &b).await;
    case.check("step 2").await;

    case.disconnect(W1).await;
    let attempts = case.attempts(B).await;
    assert_eq!(attempts.len(), 10, "after 3: att(B) has 10 rows");
    assert_eq!(
        verdicts(&attempts).pop(),
        Some((
            AttemptOutcome::Failed,
            Some(AttemptFailureReason::WorkerLost)
        )),
        "after 3: att(B) newest"
    );
    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::FailedPermanent,
        "after 3: sb(B).status"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::DependencyFailed,
        "after 3: sb(A).status"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Failed,
        "after 3: evaluation(E1).status"
    );
    assert_eq!(
        case.counters(e1).await,
        [2, 0, 2, 0, 0],
        "after 3: counters(E1)"
    );
    assert!(case.pending(&b).await, "after 3: pending(build:B)");
    assert_eq!(
        closes(&case.assignments(&b).await),
        vec![(a1, Some(DispatchedJobOutcome::Abandoned))],
        "after 3: dj(build:B)"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn w07_an_attempt_closed_for_another_reason_restarts_the_lost_worker_streak() {
    let e1 = EvaluationId::now_v7();
    let seed = lost_workers(shape().one(e1, A, A_OUT), 9)
        .attempt(AttemptOutcome::Failed, Some(AttemptFailureReason::Oom));
    let case = SchedulerCase::start(seed).await;
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    case.request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A");
    case.report_building(W1, &a).await;
    case.check("step 1").await;

    case.disconnect(W1).await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 2: sb(A).status"
    );
    let attempts = case.attempts(A).await;
    assert_eq!(attempts.len(), 11, "after 2: att(A) has 11 rows");
    assert_eq!(
        verdicts(&attempts).pop(),
        Some((
            AttemptOutcome::Aborted,
            Some(AttemptFailureReason::WorkerLost)
        )),
        "after 2: att(A) newest"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Building,
        "after 2: evaluation(E1).status"
    );
    assert_eq!(
        case.counters(e1).await,
        [1, 1, 0, 1, 0],
        "after 2: counters(E1)"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn w08_a_lost_eval_worker_sends_the_evaluation_to_waiting_until_an_eval_worker_connects() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1)).await;
    let key = eval_key(e1);
    let a1 = case.evalrun(W1, e1).await;
    case.advance_evaluation(W1, &key, EvaluationStatus::EvaluatingDerivation)
        .await;
    case.check("step 0").await;

    case.disconnect(W1).await;
    let no_eval_workers = WaitingReason::eval_workers(EvalCapability::Eval, 0).to_json();
    assert_eq!(
        closes(&case.assignments(&key).await),
        vec![(a1, Some(DispatchedJobOutcome::Abandoned))],
        "after 1: dj(eval:E1)"
    );
    let waiting = waiting_of(&case, e1).await;
    assert_eq!(
        waiting,
        (EvaluationStatus::Waiting, Some(no_eval_workers)),
        "after 1: evaluation(E1) Waiting on eval_workers"
    );
    assert_eq!(case.active(&key).await, None, "after 1: active(eval:E1)");
    case.check("step 1").await;

    case.refresh_waiting_state().await;
    assert_eq!(waiting_of(&case, e1).await, waiting, "after 2: unchanged");
    case.check("step 2").await;

    case.connect(W2, w_all()).await;
    case.check("step 3").await;

    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_of(&case, e1).await,
        (EvaluationStatus::Queued, None),
        "after 4: evaluation(E1) Queued, waiting_reason NULL"
    );
    case.check("step 4").await;

    case.assign_queued_evals().await;
    let assignment = case
        .request_job(W2, JobKind::Flake)
        .await
        .expect("after 5: W2 gets eval:E1");
    let a2 = assignment.assignment_id();
    let rows = case.assignments(&key).await;
    assert_eq!(
        closes(&rows),
        vec![(a1, Some(DispatchedJobOutcome::Abandoned)), (a2, None)],
        "after 5: dj(eval:E1)"
    );
    assert_eq!(rows[1].worker_id, W2, "after 5: dj(eval:E1)[1].worker_id");
    let Job::Flake(flake) = &assignment.job else {
        panic!("after 5: a flake job, got {:?}", assignment.job);
    };
    assert_eq!(
        flake.steps,
        vec![
            FlakeStep::FetchFlake,
            FlakeStep::EvaluateFlake,
            FlakeStep::EvaluateDerivations
        ],
        "after 5: result.job.steps"
    );
    case.check("step 5").await;

    case.finish().await;
}

#[tokio::test]
async fn w09_ten_eval_dispatches_fail_the_evaluation_and_nine_wait_for_eval_workers() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let seed = closed_eval_rows(shape().evalq(e1), 7).evalq(e2);
    let case = SchedulerCase::start(closed_eval_rows(seed, 6)).await;
    case.connect(W1, w_all().slots(2)).await;
    let (k1, k2) = (eval_key(e1), eval_key(e2));

    case.assign_queued_evals().await;
    let mut taken = Vec::new();
    for _ in 0..2 {
        let assignment = case
            .request_job(W1, JobKind::Flake)
            .await
            .expect("after 1: W1 gets an eval job");
        taken.push(assignment.job_id().to_owned());
    }
    assert_eq!(
        sorted(taken),
        sorted(vec![k1.clone(), k2.clone()]),
        "after 1: W1 runs eval:E1 and eval:E2"
    );
    case.check("step 1").await;

    case.report_status(W1, &k1, EvaluationStatus::Fetching)
        .await;
    case.report_status(W1, &k2, EvaluationStatus::Fetching)
        .await;
    case.check("step 2").await;

    case.disconnect(W1).await;
    let failed = case.evaluation(e1).await;
    assert_eq!(
        failed.status,
        EvaluationStatus::Failed,
        "after 3: evaluation(E1).status"
    );
    assert!(
        failed.finished_at.is_some(),
        "after 3: evaluation(E1).finished_at set"
    );
    let text = "evaluation was dispatched 10 times and each worker disconnected before reporting a result; giving up";
    let messages = case.messages(e1).await;
    assert!(
        messages.iter().any(|m| m.level == MessageLevel::Error
            && m.source.as_deref() == Some("scheduler")
            && m.message == text),
        "after 3: evaluation_message(E1) names the lost workers, got {messages:?}"
    );
    let waiting = case.evaluation(e2).await;
    assert_eq!(
        waiting.status,
        EvaluationStatus::Waiting,
        "after 3: evaluation(E2).status"
    );
    assert!(
        matches!(
            waiting
                .waiting_reason
                .as_ref()
                .and_then(WaitingReason::from_json),
            Some(WaitingReason::EvalWorkers { .. })
        ),
        "after 3: waiting_reason(E2).kind == eval_workers, got {:?}",
        waiting.waiting_reason
    );
    for (key, rows) in [(&k1, 13), (&k2, 12)] {
        let dispatched = case.assignments(key).await;
        assert_eq!(dispatched.len(), rows, "after 3: dj({key}) rows");
        assert!(
            dispatched.iter().all(|row| row.finished_at.is_some()),
            "after 3: every dj({key}) row closed"
        );
        assert_eq!(
            dispatched.last().and_then(|row| row.outcome),
            Some(DispatchedJobOutcome::Abandoned),
            "after 3: the newest dj({key}) row Abandoned"
        );
    }
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn w10_a_worker_without_build_gets_no_substitute_job() {
    let case = SchedulerCase::start(shape().passthrough(EvaluationId::now_v7())).await;
    case.connect(W1, w_eval()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    case.check("step 1").await;

    let nothing = case.request_job(W1, JobKind::Build).await;
    assert!(nothing.is_none(), "after 2: result == nothing");
    assert_eq!(case.assignments(&a).await, vec![], "after 2: dj == []");
    assert_eq!(case.attempts(A).await, vec![], "after 2: att(A) == []");
    assert!(case.pending(&a).await, "after 2: pending(build:A)");
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn w11_a_network_worker_without_build_gets_the_download_job() {
    let seed = shape()
        .one(EvaluationId::now_v7(), A, A_OUT)
        .system("builtin")
        .fixed_output();
    let case = SchedulerCase::start(seed).await;
    case.connect(W1, w_network_eval()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    let assignment = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets download:A");
    assert_eq!(assignment.job_id(), a, "after 1: result.job_id");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn w12_a_draining_worker_keeps_its_job_and_gets_no_offers_and_no_new_job() {
    let case = SchedulerCase::start(shape().two(EvaluationId::now_v7())).await;
    case.connect(W1, w_all().slots(2)).await;
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    let first = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets a first job");
    let second = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets a second job");
    assert_eq!(
        sorted(vec![first.job_id().to_owned(), second.job_id().to_owned()]),
        sorted(vec![a.clone(), b.clone()]),
        "after 1: W1 runs A and B"
    );
    let (a1, a2) = if first.job_id() == a {
        (first.assignment_id(), second.assignment_id())
    } else {
        (second.assignment_id(), first.assignment_id())
    };
    drain_signals(&case, &[W1]);
    case.check("step 1").await;

    case.fail(
        W1,
        &b,
        a2,
        failure(BuildFailureKind::Canceled).elapsed_ms(1),
    )
    .await;
    assert!(!case.pending(&b).await, "after 2: pending(build:B)");
    assert_eq!(
        closes(&case.assignments(&b).await),
        vec![(a2, Some(DispatchedJobOutcome::Abandoned))],
        "after 2: dj(build:B)"
    );
    assert_eq!(
        case.attempt_outcomes(B).await,
        vec![AttemptOutcome::Aborted],
        "after 2: att(B)"
    );
    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::Queued,
        "after 2: sb(B).status"
    );
    assert_eq!(case.signals(W1), vec![], "after 2: signals(W1)");
    case.check("step 2").await;

    case.draining(W1).await;
    assert_eq!(
        case.active(&a).await.as_deref(),
        Some(W1),
        "after 3: active(build:A)"
    );
    assert_eq!(
        case.remaining_capacity(W1, JobKind::Build).await,
        0,
        "after 3: remaining_capacity(W1, Build)"
    );
    assert_eq!(case.signals(W1), vec![], "after 3: signals(W1)");
    case.check("step 3").await;

    case.resync_startable_set().await;
    assert_eq!(case.signals(W1), vec![], "after 4: signals(W1)");
    case.check("step 4").await;

    let nothing = case.request_job(W1, JobKind::Build).await;
    assert!(nothing.is_none(), "after 5: result == nothing");
    assert!(case.pending(&b).await, "after 5: pending(build:B)");
    case.check("step 5").await;

    let before = (
        case.assignments_of(W1).await,
        case.pending(&b).await,
        case.active(&a).await,
        case.remaining_capacity(W1, JobKind::Build).await,
    );
    case.draining(W1).await;
    let after = (
        case.assignments_of(W1).await,
        case.pending(&b).await,
        case.active(&a).await,
        case.remaining_capacity(W1, JobKind::Build).await,
    );
    assert_eq!(after, before, "after 6: nothing changed");
    assert_eq!(case.signals(W1), vec![], "after 6: signals(W1)");
    case.check("step 6").await;

    case.report_building(W1, &a).await;
    case.commit_nar(output_nar(A, A_OUT)).await;
    case.complete(W1, &a, a1, Vec::new(), 5).await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Completed,
        "after 7: sb(A).status"
    );
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Completed))],
        "after 7: dj(build:A)"
    );
    case.check("step 7").await;

    case.finish().await;
}

fn heartbeat_timeout(case: &SchedulerCase) -> Duration {
    Duration::from_secs(case.ctx.config.proto.worker_heartbeat_timeout_secs)
}

#[tokio::test]
async fn w13_the_liveness_pass_drops_a_silent_worker_like_a_disconnect() {
    let seed = shape().one(EvaluationId::now_v7(), A, A_OUT);
    let case = SchedulerCase::start(seed).await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    let after_connect = gradient_types::now();
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    let a1 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A")
        .assignment_id();
    case.report_building(W1, &a).await;
    drain_signals(&case, &[W1, W2]);
    case.check("step 1").await;

    let next_heartbeat = after_connect + Duration::from_millis(1);
    case.heartbeat(W2, next_heartbeat);

    case.worker_liveness(next_heartbeat + heartbeat_timeout(&case))
        .await;
    assert_eq!(case.totals().await.workers, 1, "after 3: counts().workers");
    assert!(
        case.connections(W1).await[0].disconnected_at.is_some(),
        "after 3: worker_connection(W1)[0].disconnected_at set"
    );
    assert_eq!(
        case.connections(W2).await[0].disconnected_at,
        None,
        "after 3: worker_connection(W2) open"
    );
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Abandoned))],
        "after 3: dj(build:A)"
    );
    assert_eq!(
        verdicts(&case.attempts(A).await),
        vec![(
            AttemptOutcome::Aborted,
            Some(AttemptFailureReason::WorkerLost)
        )],
        "after 3: att(A)"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 3: sb(A).status"
    );
    assert!(case.pending(&a).await, "after 3: pending(build:A)");
    let signals = case.signals(W1);
    assert!(
        matches!(signals.as_slice(), [SessionSignal::Close { .. }]),
        "after 3: signals(W1) == [Close], got {signals:?}"
    );
    assert_eq!(case.signals(W2), vec![], "after 3: signals(W2)");
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn w14_a_worker_silent_below_the_timeout_stays_connected() {
    let case = SchedulerCase::start(shape()).await;
    let before_connect = gradient_types::now();
    case.connect(W1, w_all()).await;

    case.worker_liveness(before_connect + heartbeat_timeout(&case))
        .await;
    assert_eq!(case.totals().await.workers, 1, "after 1: counts().workers");
    assert_eq!(case.signals(W1), vec![], "after 1: signals(W1)");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn w39_a_zero_heartbeat_timeout_disables_the_liveness_pass() {
    let case =
        SchedulerCase::start_with(shape(), |c| c.proto.worker_heartbeat_timeout_secs = 0).await;
    case.connect(W1, w_all()).await;

    assert_eq!(
        case.liveness_period(),
        None,
        "after 2: no liveness pass runs"
    );
    assert_eq!(case.totals().await.workers, 1, "after 2: counts().workers");
    assert_eq!(case.signals(W1), vec![], "after 2: signals(W1)");
    assert_eq!(
        case.connections(W1).await[0].disconnected_at,
        None,
        "after 2: worker_connection(W1) open"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn reattached_worker_gets_queued_job_after_restart_without_resending_limit() {
    let case = SchedulerCase::start(shape().two(EvaluationId::now_v7())).await;
    case.connect(W1, w_all()).await;
    assert!(
        case.job_limit(W1, JobKind::Build, 1).await.is_empty(),
        "after 1: no build is queued yet"
    );

    case.respawn_core().await;
    case.reattach(W1, &[]).await;
    case.admit_startable_moves().await;

    assert_eq!(
        case.next_assignment(W1).await.job_id(),
        case.key(A).await,
        "after 2: W1 gets build:A with the limit it sent before the restart"
    );
    case.finish().await;
}

#[tokio::test]
async fn w15_reattached_jobs_are_active_again_after_a_core_respawn() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(
        shape()
            .two(e1)
            .add_missing_cached_build_input(B, D, D_OUT)
            .evalq(e2),
    )
    .await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    let (a, b, eval) = (case.key(A).await, case.key(B).await, eval_key(e2));

    case.admit_startable_moves().await;
    case.assign_queued_evals().await;
    let build = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A");
    assert_eq!(build.job_id(), a, "after 1: W1 takes the better scored A");
    let flake = case
        .request_job(W2, JobKind::Flake)
        .await
        .expect("after 1: W2 gets eval:E2");
    assert_eq!(flake.job_id(), eval, "after 1: W2 takes eval:E2");
    let (a1, a2) = (build.assignment_id(), flake.assignment_id());
    case.check("step 1").await;

    case.report_building(W1, &a).await;
    case.report_status(W2, &eval, EvaluationStatus::Fetching)
        .await;
    case.check("step 2").await;

    let rows = (case.assignments(&a).await, case.assignments(&eval).await);
    case.respawn_core().await;
    assert_eq!(
        case.totals().await,
        Totals {
            workers: 0,
            pending: 0,
            active: 0
        },
        "after 3: counts()"
    );
    case.check("step 3").await;

    case.reattach(W1, &[(&a, a1)]).await;
    case.reattach(W2, &[(&eval, a2)]).await;
    assert_eq!(
        (case.assignments(&a).await, case.assignments(&eval).await),
        rows,
        "after 4: dj(build:A), dj(eval:E2) unchanged"
    );
    assert!(
        rows.0
            .iter()
            .chain(&rows.1)
            .all(|r| r.finished_at.is_none()),
        "after 4: dj(build:A), dj(eval:E2) open"
    );
    for worker in [W1, W2] {
        assert_eq!(
            case.connections(worker).await.len(),
            1,
            "after 4: worker_connection({worker}) has no new rows"
        );
    }
    assert_eq!(
        case.active(&a).await.as_deref(),
        Some(W1),
        "after 4: active(build:A)"
    );
    assert_eq!(
        case.active(&eval).await.as_deref(),
        Some(W2),
        "after 4: active(eval:E2)"
    );
    assert!(!case.pending(&b).await, "after 4: pending(build:B)");
    assert_eq!(case.totals().await.active, 2, "after 4: counts().active");
    drain_signals(&case, &[W1, W2]);
    case.check("step 4").await;

    case.resync_startable_set().await;
    case.assign_queued_evals().await;
    assert!(case.pending(&b).await, "after 5: pending(build:B)");
    assert!(!case.pending(&eval).await, "after 5: pending(eval:E2)");
    assert_eq!(case.signals(W1), vec![], "after 5: signals(W1)");
    case.check("step 5").await;

    case.commit_nar(output_nar(A, A_OUT)).await;
    case.complete(W1, &a, a1, Vec::new(), 5).await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Completed,
        "after 6: sb(A).status"
    );
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Completed))],
        "after 6: dj(build:A)"
    );
    case.check("step 6").await;

    case.finish().await;
}

#[tokio::test]
async fn w16_reattaching_a_job_of_a_closed_row_does_not_reopen_the_row() {
    let seed = shape()
        .one(EvaluationId::now_v7(), A, A_OUT)
        .open_assignment()
        .by_worker(W1)
        .dispatched_at(ago(3600));
    let case = SchedulerCase::start(seed).await;
    let a = case.key(A).await;
    case.connect(W1, w_all()).await;
    let rows = case.assignments(&a).await;
    let [row] = rows.as_slice() else {
        panic!("after 0: dj(build:A) has a single row, got {rows:?}");
    };
    assert_eq!(
        row.outcome,
        Some(DispatchedJobOutcome::Abandoned),
        "after 0: dj(build:A) == [{{Abandoned}}]"
    );
    let seeded = row.id;
    case.check("step 0").await;

    case.respawn_core().await;
    case.check("step 1").await;

    case.reattach(W1, &[(&a, seeded)]).await;
    assert_eq!(
        case.active(&a).await.as_deref(),
        Some(W1),
        "after 2: active(build:A)"
    );
    case.check("step 2").await;

    case.commit_nar(output_nar(A, A_OUT)).await;
    case.complete(W1, &a, seeded, Vec::new(), 5).await;
    assert_eq!(
        case.assignments(&a).await,
        rows,
        "after 3: dj(build:A) == [{{Abandoned}}] unchanged"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 3: sb(A).status"
    );
    assert_eq!(case.attempts(A).await, vec![], "after 3: att(A) == []");
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn w17_each_sampling_pass_writes_a_row_per_connected_worker() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all().slots(2)).await;
    case.connect(W2, w_all()).await;
    let caps = serde_json::to_value(&w_all().caps).expect("the handshake flags as JSON");

    case.admit_startable_moves().await;
    case.request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A");
    case.check("step 1").await;

    case.draining(W2).await;
    case.check("step 2").await;

    case.sample_workers().await;
    assert_eq!(
        case.worker_samples().await.len(),
        2,
        "after 3: worker_sample rows"
    );
    let w1: Vec<_> = case
        .samples(W1)
        .await
        .into_iter()
        .map(|s| {
            (
                s.assigned_jobs,
                s.max_concurrent_builds,
                s.state,
                s.capabilities,
            )
        })
        .collect();
    assert_eq!(
        w1,
        vec![(1, 2, WorkerSampleState::Active, caps)],
        "after 3: worker_sample of W1"
    );
    let w2: Vec<_> = case
        .samples(W2)
        .await
        .into_iter()
        .map(|s| (s.assigned_jobs, s.state))
        .collect();
    assert_eq!(
        w2,
        vec![(0, WorkerSampleState::Draining)],
        "after 3: worker_sample of W2"
    );
    case.check("step 3").await;

    case.disconnect(W2).await;
    case.sample_workers().await;
    let samples = case.worker_samples().await;
    assert_eq!(samples.len(), 3, "after 4: worker_sample rows");
    assert_eq!(
        samples.last().map(|s| s.worker_id.as_str()),
        Some(W1),
        "after 4: the new row is W1's"
    );
    case.check("step 4").await;

    case.finish().await;
}

#[tokio::test]
async fn w18_revoking_a_project_aborts_its_active_job_and_closes_the_row() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(
        shape()
            .one(e1, A, A_OUT)
            .add_missing_cached_build_input(A, D, D_OUT)
            .one(e2, B, B_OUT),
    )
    .await;
    let (p1, p2) = (case.db.project_of(e1).await, case.db.project_of(e2).await);
    case.connect_for_projects(W1, w_all().slots(1), &[p1, p2])
        .await;
    case.connect_for_projects(W2, w_all(), &[p2]).await;
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    let assignment = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets a job");
    assert_eq!(
        assignment.job_id(),
        b,
        "after 1: W1 takes the better scored B"
    );
    let a1 = assignment.assignment_id();
    drain_signals(&case, &[W1, W2]);
    case.check("step 1").await;

    case.report_building(W1, &b).await;
    case.check("step 2").await;

    case.revoke(W1, &[p2]).await;
    assert!(case.pending(&b).await, "after 3: pending(build:B)");
    assert_eq!(
        closes(&case.assignments(&b).await),
        vec![(a1, Some(DispatchedJobOutcome::Abandoned))],
        "after 3: dj(build:B)"
    );
    let status = case.sb(B).await.status;
    assert!(
        matches!(status, BuildStatus::Building | BuildStatus::Queued),
        "after 3: sb(B).status == Building or Queued, got {status:?}"
    );
    let signals = case.signals(W1);
    assert!(
        matches!(signals.as_slice(), [
            SessionSignal::Abort { job_id, reason },
        ] if *job_id == b && reason == DEACTIVATED),
        "after 3: signals(W1) == [Abort{{build:B, {DEACTIVATED:?}}}], got {signals:?}"
    );
    case.check("step 3").await;

    let taken = case.request_job(W2, JobKind::Build).await;
    assert_eq!(
        taken.as_ref().map(|j| j.job_id().to_owned()),
        Some(b.clone()),
        "after 4: result.job_id"
    );
    assert_eq!(
        case.open_assignment(&b).await.map(|row| row.worker_id),
        Some(W2.to_owned()),
        "after 4: open(build:B).worker_id"
    );
    case.check("step 4").await;

    let taken = case.request_job(W1, JobKind::Build).await;
    assert_eq!(
        taken.as_ref().map(|j| j.job_id().to_owned()),
        Some(a.clone()),
        "after 5: W1 gets build:A"
    );
    case.check("step 5").await;

    case.finish().await;
}

#[tokio::test]
async fn w19_a_revoke_without_active_jobs_only_narrows_the_offers() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT).one(e2, B, B_OUT)).await;
    let (p1, p2) = (case.db.project_of(e1).await, case.db.project_of(e2).await);
    case.connect_for_projects(W1, w_all().slots(2), &[p1, p2])
        .await;
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    drain_signals(&case, &[W1]);
    case.check("step 1").await;

    case.revoke(W1, &[p1]).await;
    assert_eq!(case.assignments(&a).await, vec![], "after 2: dj(build:A)");
    assert_eq!(case.assignments(&b).await, vec![], "after 2: dj(build:B)");
    assert_eq!(case.signals(W1), vec![], "after 2: signals(W1)");
    case.check("step 2").await;

    let first = case.request_job(W1, JobKind::Build).await;
    let second = case.request_job(W1, JobKind::Build).await;
    assert_eq!(
        first.as_ref().map(|j| j.job_id().to_owned()),
        Some(b),
        "after 3: the first request hands out B"
    );
    assert!(
        second.is_none(),
        "after 3: the second request gets nothing, A stays revoked"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn w20_a_reauth_request_goes_only_to_a_connected_worker() {
    let case = SchedulerCase::start(shape()).await;
    case.connect(W1, w_all()).await;

    case.request_reauth(W1).await;
    assert_eq!(
        case.signals(W1),
        vec![SessionSignal::Reauth],
        "after 1: signals(W1)"
    );
    case.check("step 1").await;

    case.request_reauth(W9).await;
    assert_eq!(case.signals(W1), vec![], "after 2: no signal to W1");
    assert_eq!(case.signals(W9), vec![], "after 2: no signal to W9");
    case.check("step 2").await;

    case.disconnect(W1).await;
    case.request_reauth(W1).await;
    let signals = case.signals(W1);
    assert!(
        matches!(signals.as_slice(), [SessionSignal::Close { .. }]),
        "after 3: signals(W1) == [Close] only, got {signals:?}"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn w21_a_reauth_result_replaces_the_granted_projects() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT).one(e2, B, B_OUT)).await;
    let (p1, p2) = (case.db.project_of(e1).await, case.db.project_of(e2).await);
    case.connect_for_projects(W1, w_all().slots(2), &[p1]).await;
    let b = case.key(B).await;

    case.admit_startable_moves().await;
    drain_signals(&case, &[W1]);
    case.check("step 1").await;

    case.reauth_result(W1, &[p2]).await;
    case.check("step 2").await;

    let first = case.request_job(W1, JobKind::Build).await;
    let second = case.request_job(W1, JobKind::Build).await;
    assert_eq!(
        first.as_ref().map(|j| j.job_id().to_owned()),
        Some(b),
        "after 3: the first request hands out B"
    );
    assert!(second.is_none(), "after 3: the second request gets nothing");
    let signals = case.signals(W1);
    assert!(
        !signals
            .iter()
            .any(|s| matches!(s, SessionSignal::Abort { .. })),
        "after 3: signals(W1) contains no Abort, got {signals:?}"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn w22_a_reauth_result_without_a_granted_project_aborts_its_running_job() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT)).await;
    let p1 = case.db.project_of(e1).await;
    case.connect_for_projects(W1, w_all(), &[p1]).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    let a1 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A")
        .assignment_id();
    case.report_building(W1, &a).await;
    drain_signals(&case, &[W1]);
    case.check("step 1").await;

    case.reauth_result(W1, &[ProjectId::now_v7()]).await;
    assert_eq!(
        case.open_assignment(&a).await,
        None,
        "after 2: open(build:A)"
    );
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Abandoned))],
        "after 2: dj(build:A)"
    );
    assert_eq!(case.active(&a).await, None, "after 2: active(build:A)");
    assert!(case.pending(&a).await, "after 2: pending(build:A)");
    let signals = case.signals(W1);
    assert!(
        matches!(signals.as_slice(), [
            SessionSignal::Abort { job_id, reason },
        ] if *job_id == a && reason == DEACTIVATED),
        "after 2: signals(W1) == [Abort{{build:A, {DEACTIVATED:?}}}], got {signals:?}"
    );
    case.check("step 2").await;

    case.reauth_result(W1, &[p1]).await;
    let a2 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 3: W1 gets build:A again")
        .assignment_id();
    case.report_building(W1, &a).await;
    case.commit_nar(output_nar(A, A_OUT)).await;
    case.complete(W1, &a, a2, Vec::new(), 5).await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Completed,
        "after 3: sb(A).status"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn w43_a_narrowing_replace_never_offers_the_aborted_job_back_to_the_worker() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(
        shape()
            .one(e1, A, A_OUT)
            .one(e2, B, B_OUT)
            .add_missing_cached_build_input(A, D, D_OUT),
    )
    .await;
    let (p1, p2) = (case.db.project_of(e1).await, case.db.project_of(e2).await);
    case.connect_for_projects(W1, w_all().slots(2), &[p1, p2])
        .await;
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    let assignment = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets a job");
    assert_eq!(assignment.job_id(), b, "after 1: W1 takes B");
    case.report_building(W1, &b).await;
    drain_signals(&case, &[W1]);
    case.check("step 1").await;

    case.replace_authorization(W1, only(&[p1]), w_all().caps)
        .await;
    assert!(case.pending(&b).await, "after 2: pending(build:B)");
    assert_eq!(case.active(&b).await, None, "after 2: active(build:B)");
    case.check("step 2").await;

    let first = case.request_job(W1, JobKind::Build).await;
    let second = case.request_job(W1, JobKind::Build).await;
    assert_eq!(
        first.as_ref().map(|j| j.job_id().to_owned()),
        Some(a),
        "after 3: W1 gets only A"
    );
    assert!(second.is_none(), "after 3: W1 never gets B back");
    case.check("step 3").await;

    case.connect_for_projects(W2, w_all(), &[p2]).await;
    let taken = case.request_job(W2, JobKind::Build).await;
    assert_eq!(
        taken.as_ref().map(|j| j.job_id().to_owned()),
        Some(b.clone()),
        "after 4: W2 takes B"
    );
    assert_eq!(
        case.active(&b).await.as_deref(),
        Some(W2),
        "after 4: active(build:B)"
    );
    case.check("step 4").await;

    case.finish().await;
}

#[tokio::test]
async fn w45_a_narrowing_replace_inside_the_abort_grace_never_runs_the_aborted_job_again() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT)).await;
    let p1 = case.db.project_of(e1).await;
    case.connect_for_projects(W1, w_all(), &[p1]).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    case.request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A");
    case.report_building(W1, &a).await;
    drain_signals(&case, &[W1]);
    case.check("step 1").await;

    case.abort_evaluation(e1).await;
    drain_signals(&case, &[W1]);
    case.check("step 2").await;

    case.replace_authorization(W1, only(&[]), w_all().caps)
        .await;
    assert!(!case.pending(&a).await, "after 3: pending(build:A)");
    assert_eq!(
        case.active(&a).await.as_deref(),
        Some(W1),
        "after 3: active(build:A) waits for the abort confirmation"
    );
    case.check("step 3").await;

    case.connect_for_projects(W2, w_all(), &[p1]).await;
    assert!(
        case.request_job(W2, JobKind::Build).await.is_none(),
        "after 4: W2 never gets build:A of the aborted evaluation"
    );
    case.check("step 4").await;

    case.finish().await;
}

#[tokio::test]
async fn w44_switching_exec_off_aborts_the_running_exec_job_and_offers_no_more() {
    let case = with_queued_job(EvaluationId::now_v7(), spec()).await;
    case.connect(W1, w_exec(inventory())).await;
    case.assign_exec_jobs().await;
    let job = case
        .request_job(W1, JobKind::Exec)
        .await
        .expect("after 1: W1 gets the exec job")
        .job_id()
        .to_owned();
    drain_signals(&case, &[W1]);
    case.check("step 1").await;

    let mut without_exec = w_exec(inventory()).caps;
    without_exec.exec = false;
    case.replace_authorization(W1, ProjectAccess::AllProjects, without_exec)
        .await;
    let signals = case.signals(W1);
    assert!(
        signals.iter().any(|s| matches!(s,
            SessionSignal::Abort { job_id, reason }
                if *job_id == job && reason == CAPABILITY_LOST)),
        "after 2: signals(W1) contains Abort{{{job}, {CAPABILITY_LOST:?}}}, got {signals:?}"
    );
    assert_eq!(case.active(&job).await, None, "after 2: active(exec job)");
    case.check("step 2").await;

    let statuses: Vec<ExecJobStatus> = case
        .db
        .rows::<exec_job::Entity>()
        .await
        .into_iter()
        .map(|row| row.status)
        .collect();
    assert_eq!(
        statuses,
        vec![ExecJobStatus::Queued],
        "after 3: exec_job.status"
    );
    case.assign_exec_jobs().await;
    assert!(
        case.request_job(W1, JobKind::Exec).await.is_none(),
        "after 3: W1 gets no further exec job"
    );
    case.check("step 3").await;

    let w2_inventory = ExecInventory {
        labels: vec![W2.into()],
        ..inventory()
    };
    case.connect(W2, w_exec(w2_inventory)).await;
    case.assign_exec_jobs().await;
    assert!(
        case.request_job(W1, JobKind::Exec).await.is_none(),
        "after 4: W1 still gets no exec job"
    );
    assert_eq!(
        case.request_job(W2, JobKind::Exec)
            .await
            .map(|j| j.job_id().to_owned()),
        Some(job),
        "after 4: W2 takes the requeued exec job"
    );
    case.check("step 4").await;

    case.finish().await;
}

#[tokio::test]
async fn w46_a_reconnect_without_the_project_inside_the_reclaim_grace_requeues_the_held_job() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT)).await;
    let p1 = case.db.project_of(e1).await;
    case.connect_reclaiming_for_projects(W1, w_all(), &[p1])
        .await;
    let (a, a1) = building_on_w1(&case).await;
    case.disconnect(W1).await;
    case.check("step 2").await;

    case.connect_reclaiming_for_projects(W1, w_all(), &[]).await;
    let reclaimed = case.reclaim(W1, &[a1]).await;
    assert!(
        reclaimed.reattached.is_empty(),
        "after 3: reclaimed.reattached"
    );
    assert!(
        case.signals(W1)
            .iter()
            .any(|s| matches!(s, SessionSignal::Abort { job_id, .. } if *job_id == a)),
        "after 3: W1 gets an abort for build:A"
    );
    assert!(case.pending(&a).await, "after 3: pending(build:A)");
    assert_eq!(case.active(&a).await, None, "after 3: active(build:A)");
    case.check("step 3").await;

    assert!(
        case.request_job(W1, JobKind::Build).await.is_none(),
        "after 4: W1 never gets build:A back"
    );
    case.connect_for_projects(W2, w_all(), &[p1]).await;
    let taken = case.request_job(W2, JobKind::Build).await;
    assert_eq!(
        taken.as_ref().map(|j| j.job_id().to_owned()),
        Some(a.clone()),
        "after 4: W2 takes build:A"
    );
    case.check("step 4").await;

    case.finish().await;
}

#[tokio::test]
async fn w47_a_reconnect_that_keeps_the_project_restores_the_held_job() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT)).await;
    let p1 = case.db.project_of(e1).await;
    case.connect_reclaiming_for_projects(W1, w_all(), &[p1])
        .await;
    let (a, a1) = building_on_w1(&case).await;
    case.disconnect(W1).await;

    case.connect_reclaiming_for_projects(W1, w_all(), &[p1])
        .await;
    let reclaimed = case.reclaim(W1, &[a1]).await;
    assert_eq!(
        reattached_keys(&reclaimed),
        vec![(a.clone(), a1)],
        "after 2: reclaimed.reattached"
    );
    assert!(
        !case
            .signals(W1)
            .iter()
            .any(|s| matches!(s, SessionSignal::Abort { .. })),
        "after 2: W1 gets no abort"
    );
    assert_eq!(
        case.active(&a).await.as_deref(),
        Some(W1),
        "after 2: active(build:A)"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn w48_same_project_access_aborts_nothing_then_revoking_one_project_requeues_only_its_build()
{
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT).one(e2, B, B_OUT)).await;
    let (p1, p2) = (case.db.project_of(e1).await, case.db.project_of(e2).await);
    case.connect_for_projects(W1, w_all().slots(2), &[p1, p2])
        .await;
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    let first = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("After 1: W1 gets the first build");
    let second = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 received the second build");
    assert_eq!(
        sorted(vec![first.job_id().to_owned(), second.job_id().to_owned()]),
        sorted(vec![a.clone(), b.clone()]),
        "after 1: W1 took build:A and build:B"
    );
    let b1 = if first.job_id() == b {
        first.assignment_id()
    } else {
        second.assignment_id()
    };
    case.report_building(W1, &a).await;
    case.report_building(W1, &b).await;
    drain_signals(&case, &[W1]);
    case.check("step 1").await;

    case.replace_authorization(W1, only(&[p1, p2]), w_all().caps)
        .await;
    assert_eq!(
        case.active(&a).await.as_deref(),
        Some(W1),
        "after 2: active(build:A)"
    );
    assert_eq!(
        case.active(&b).await.as_deref(),
        Some(W1),
        "after 2: active(build:B)"
    );
    let signals = case.signals(W1);
    assert!(
        !signals
            .iter()
            .any(|s| matches!(s, SessionSignal::Abort { .. })),
        "Abort does not appear in signals(W1) after 2. Actual value: {signals:?}"
    );
    case.check("step 2").await;

    case.revoke(W1, &[p2]).await;
    assert_eq!(
        case.active(&a).await.as_deref(),
        Some(W1),
        "After 3: active(build:A)"
    );
    assert!(
        case.pending(&b).await,
        "The state after 3 is pending(build:B)."
    );
    assert_eq!(case.active(&b).await, None, "After 3: active(build:B)");
    let signals = case.signals(W1);
    assert!(
        matches!(signals.as_slice(), [
            SessionSignal::Abort { job_id, reason },
        ] if *job_id == b && reason == DEACTIVATED),
        "After 3 rounds, signals(W1) == [Abort{{build:B, {DEACTIVATED:?}}}], actual {signals:?}"
    );
    assert_eq!(
        closes(&case.assignments(&b).await),
        vec![(b1, Some(DispatchedJobOutcome::Abandoned))],
        "After 3: dj(build:B)"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn w23_a_fixed_output_build_needs_network() {
    only_a_network_worker_gets(shape().one(EvaluationId::now_v7(), A, A_OUT).fixed_output()).await;
}

#[tokio::test]
async fn w24_a_substitute_needs_network() {
    only_a_network_worker_gets(shape().passthrough(EvaluationId::now_v7())).await;
}

#[tokio::test]
async fn w25_a_download_needs_network() {
    only_a_network_worker_gets(
        shape()
            .one(EvaluationId::now_v7(), A, A_OUT)
            .system("builtin")
            .fixed_output(),
    )
    .await;
}

#[tokio::test]
async fn w26_a_reclaiming_worker_keeps_its_build_building_across_a_disconnect() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_reclaiming(W1, w_all()).await;
    let (a, a1) = building_on_w1(&case).await;

    case.disconnect(W1).await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 2: sb(A).status"
    );
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, None)],
        "after 2: dj(build:A) stays open"
    );
    assert_eq!(
        running(&case.attempts(A).await),
        vec![Some(a1)],
        "after 2: att(A) still Running"
    );
    assert!(!case.pending(&a).await, "after 2: pending(build:A)");
    let signals = case.signals(W1);
    assert!(
        matches!(signals.as_slice(), [SessionSignal::Close { .. }]),
        "after 2: signals(W1) == [Close], got {signals:?}"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn w27_an_unreclaimed_build_is_requeued_with_worker_lost_after_the_grace() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_reclaiming(W1, w_all()).await;
    let (a, a1) = building_on_w1(&case).await;
    case.disconnect(W1).await;

    case.requeue_unreclaimed_after(Duration::from_secs(599))
        .await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 2: sb(A).status inside the grace"
    );
    case.check("step 2").await;

    case.requeue_unreclaimed_after(Duration::from_secs(600))
        .await;
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Abandoned))],
        "after 3: dj(build:A)"
    );
    assert_eq!(
        verdicts(&case.attempts(A).await),
        vec![(
            AttemptOutcome::Aborted,
            Some(AttemptFailureReason::WorkerLost)
        )],
        "after 3: att(A)"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 3: sb(A).status"
    );
    assert!(case.pending(&a).await, "after 3: pending(build:A)");
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn w29_running_jobs_restores_a_held_build() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_reclaiming(W1, w_all()).await;
    let (a, a1) = building_on_w1(&case).await;
    case.disconnect(W1).await;

    case.connect_reclaiming(W1, w_all()).await;
    let reclaimed = case.reclaim(W1, &[a1]).await;
    assert_eq!(
        reattached_keys(&reclaimed),
        vec![(a.clone(), a1)],
        "after 2: reclaimed.reattached"
    );
    assert_eq!(reclaimed.unknown, vec![], "after 2: reclaimed.unknown");
    assert_eq!(
        case.active(&a).await.as_deref(),
        Some(W1),
        "after 2: active(build:A)"
    );
    case.check("step 2").await;

    case.commit_nar(output_nar(A, A_OUT)).await;
    case.complete(W1, &a, a1, Vec::new(), 5).await;
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Completed))],
        "after 3: dj(build:A)"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Completed,
        "after 3: sb(A).status"
    );
    assert_eq!(
        verdicts(&case.attempts(A).await),
        vec![(AttemptOutcome::Built, None)],
        "after 3: att(A)"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn w30_a_reconnect_after_the_grace_aborts_the_listed_assignment() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_reclaiming(W1, w_all()).await;
    let (a, a1) = building_on_w1(&case).await;
    case.disconnect(W1).await;
    case.requeue_unreclaimed_after(Duration::from_secs(600))
        .await;
    case.check("step 2").await;

    case.connect_reclaiming(W1, w_all()).await;
    let reclaimed = case.reclaim(W1, &[a1]).await;
    assert_eq!(
        reclaimed.unknown,
        vec![(a1, Some(a.clone()))],
        "after 3: reclaimed.unknown"
    );
    assert!(
        reclaimed.reattached.is_empty(),
        "after 3: reclaimed.reattached"
    );
    assert_eq!(
        verdicts(&case.attempts(A).await),
        vec![(
            AttemptOutcome::Aborted,
            Some(AttemptFailureReason::WorkerLost)
        )],
        "after 3: att(A) counts the loss once"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 3: sb(A).status"
    );
    assert!(case.pending(&a).await, "after 3: pending(build:A)");
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn w31_running_jobs_never_reclaim_another_workers_assignment() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_reclaiming(W1, w_all()).await;
    case.connect_reclaiming(W2, w_all()).await;
    let a = case.key(A).await;
    case.admit_startable_moves().await;
    let a2 = case
        .request_job(W2, JobKind::Build)
        .await
        .expect("after 1: W2 gets build:A")
        .assignment_id();
    case.report_building(W2, &a).await;
    case.disconnect(W2).await;
    drain_signals(&case, &[W1, W2]);
    case.check("step 1").await;

    let reclaimed = case.reclaim(W1, &[a2]).await;
    assert_eq!(
        reclaimed.unknown,
        vec![(a2, Some(a.clone()))],
        "after 2: reclaimed.unknown"
    );
    assert!(
        reclaimed.reattached.is_empty(),
        "after 2: reclaimed.reattached"
    );
    assert_eq!(case.active(&a).await, None, "after 2: active(build:A)");
    assert!(
        !case.scheduler.untracked(vec![a.clone()]).await.contains(&a),
        "after 2: build:A still held for W2"
    );
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a2, None)],
        "after 2: dj(build:A) stays open"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 2: sb(A).status"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn w32_an_unlisted_held_build_is_requeued_at_once() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_reclaiming(W1, w_all()).await;
    let (a, a1) = building_on_w1(&case).await;
    case.disconnect(W1).await;

    case.connect_reclaiming(W1, w_all()).await;
    let reclaimed = case.reclaim(W1, &[]).await;
    assert!(
        reclaimed.reattached.is_empty() && reclaimed.unknown.is_empty(),
        "after 2: nothing reclaimed, got {reclaimed:?}"
    );
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Abandoned))],
        "after 2: dj(build:A)"
    );
    assert_eq!(
        verdicts(&case.attempts(A).await),
        vec![(
            AttemptOutcome::Aborted,
            Some(AttemptFailureReason::WorkerLost)
        )],
        "after 2: att(A)"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 2: sb(A).status"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn w33_a_server_restart_keeps_a_running_build_for_its_worker() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_reclaiming(W1, w_all()).await;
    let (a, a1) = building_on_w1(&case).await;
    let before = state_of(&case, A).await;

    case.restart_server().await;
    assert_eq!(
        state_of(&case, A).await,
        before,
        "after 2: row, attempt and build unchanged"
    );
    case.check("step 2").await;

    case.connect_reclaiming(W1, w_all()).await;
    let reclaimed = case.reclaim(W1, &[a1]).await;
    assert_eq!(
        reattached_keys(&reclaimed),
        vec![(a.clone(), a1)],
        "after 3: reclaimed.reattached"
    );
    let shared_build = case.sb(A).await.id;
    assert!(
        reclaimed.reattached[0].job.derivation_build() == Some(shared_build),
        "after 3: the reattached job builds A"
    );
    assert_eq!(reclaimed.unknown, vec![], "after 3: reclaimed.unknown");
    let open_connection = case
        .connections(W1)
        .await
        .into_iter()
        .find(|row| row.disconnected_at.is_none())
        .map(|row| row.id);
    let (mut rows, attempts, build) = before;
    for row in &mut rows {
        row.worker_connection = open_connection;
    }
    assert_eq!(
        state_of(&case, A).await,
        (rows, attempts, build),
        "after 3: row moved to the new connection, attempt and build unchanged"
    );
    case.check("step 3").await;

    case.commit_nar(output_nar(A, A_OUT)).await;
    case.complete(W1, &a, a1, Vec::new(), 5).await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Completed,
        "after 4: sb(A).status"
    );
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Completed))],
        "after 4: dj(build:A)"
    );
    case.check("step 4").await;

    case.finish().await;
}

#[tokio::test]
async fn w34_a_restart_requeues_what_nobody_reclaims_after_the_grace() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_reclaiming(W1, w_all()).await;
    let (a, a1) = building_on_w1(&case).await;

    case.restart_server().await;
    case.expire_job_holds().await;
    case.run_closed_worker_job_pass().await;
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Abandoned))],
        "after 2: dj(build:A)"
    );
    assert_eq!(
        verdicts(&case.attempts(A).await),
        vec![(
            AttemptOutcome::Aborted,
            Some(AttemptFailureReason::WorkerLost)
        )],
        "after 2: att(A)"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 2: sb(A).status"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn w35_a_held_build_of_a_worker_back_on_another_instance_outlives_the_grace() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let second = case.second_instance().await;
    case.connect_reclaiming(W1, w_all()).await;
    let (a, a1) = building_on_w1(&case).await;
    case.disconnect(W1).await;

    second.connect_reclaiming(W1, w_all()).await;
    case.requeue_unreclaimed_after(Duration::from_secs(600))
        .await;
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, None)],
        "after 2: dj(build:A) stays open"
    );
    assert_eq!(
        running(&case.attempts(A).await),
        vec![Some(a1)],
        "after 2: att(A) still Running"
    );
    assert!(!case.pending(&a).await, "after 2: pending(build:A)");

    let reclaimed = second.reclaim(W1, &[a1]).await;
    assert_eq!(
        reattached_keys(&reclaimed),
        vec![(a.clone(), a1)],
        "after 3: the second instance reattaches build:A"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 3: sb(A).status"
    );
    case.check("step 3").await;
    second.check("step 3").await;

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn a_late_revoke_leaves_a_build_another_instance_reclaimed() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let second = case.second_instance().await;
    case.connect_reclaiming(W1, w_all()).await;
    let (a, a1) = building_on_w1(&case).await;
    case.disconnect(W1).await;
    second.connect_reclaiming(W1, w_all()).await;
    let reclaimed = second.reclaim(W1, &[a1]).await;

    let revoked = RevokedJobs {
        requeued_jobs: vec![(a.clone(), a1)],
        cluster_members: Vec::new(),
    };
    case.scheduler.requeue_revoked_jobs(W1, &revoked).await;

    assert_eq!(reattached_keys(&reclaimed), vec![(a.clone(), a1)]);
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, None)],
        "dj(build:A) stays open on the second instance"
    );
    assert_eq!(case.sb(A).await.status, BuildStatus::Building);
    assert!(!case.pending(&a).await, "pending(build:A)");
    case.check("after the revoke").await;
    second.check("after the revoke").await;

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn w36_an_open_row_the_reconnecting_worker_does_not_list_is_requeued() {
    let seed = shape()
        .one(EvaluationId::now_v7(), A, A_OUT)
        .build_status(BuildStatus::Building)
        .attempt(AttemptOutcome::Running, None)
        .open_assignment()
        .by_worker(W1)
        .dispatched_at(ago(60));
    let case = SchedulerCase::start(seed).await;
    let a = case.key(A).await;

    case.connect_reclaiming(W1, w_all()).await;
    let reclaimed = case.reclaim(W1, &[]).await;
    assert!(
        reclaimed.reattached.is_empty() && reclaimed.unknown.is_empty(),
        "after 1: nothing reclaimed, got {reclaimed:?}"
    );
    let rows = case.assignments(&a).await;
    assert_eq!(
        rows.iter().map(|row| row.outcome).collect::<Vec<_>>(),
        vec![Some(DispatchedJobOutcome::Abandoned)],
        "after 1: dj(build:A)"
    );
    assert_eq!(
        verdicts(&case.attempts(A).await),
        vec![(
            AttemptOutcome::Aborted,
            Some(AttemptFailureReason::WorkerLost)
        )],
        "after 1: att(A)"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 1: sb(A).status"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn w37_the_grace_end_keeps_a_row_another_instance_opened_since() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let second = case.second_instance().await;
    case.connect_reclaiming(W1, w_all()).await;
    let (a, a1) = building_on_w1(&case).await;
    case.disconnect(W1).await;

    second.connect_reclaiming(W1, w_all()).await;
    second.reclaim(W1, &[]).await;
    second.disconnect(W1).await;
    second.connect_reclaiming(W2, w_all()).await;
    second.admit_startable_moves().await;
    let a2 = second
        .request_job(W2, JobKind::Build)
        .await
        .expect("after 2: W2 gets build:A on the second instance")
        .assignment_id();
    second.report_building(W2, &a).await;
    drain_signals(&second, &[W1, W2]);
    second.check("step 2").await;

    case.requeue_unreclaimed_after(Duration::from_secs(600))
        .await;
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Abandoned)), (a2, None)],
        "after 3: dj(build:A) of W2 stays open"
    );
    assert_eq!(
        running(&case.attempts(A).await),
        vec![Some(a2)],
        "after 3: att(A) of W2 still Running"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 3: sb(A).status"
    );
    case.check("step 3").await;
    second.check("step 3").await;

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn w38_a_restarted_core_still_requeues_a_held_build_after_the_grace() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_reclaiming(W1, w_all()).await;
    let (a, a1) = building_on_w1(&case).await;
    case.disconnect(W1).await;

    case.respawn_core().await;
    case.expire_job_holds().await;
    case.run_closed_worker_job_pass().await;
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Abandoned))],
        "after 2: dj(build:A)"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 2: sb(A).status"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn w42_a_reconnected_worker_that_never_lists_running_jobs_has_its_build_requeued_after_the_grace_period()
 {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_reclaiming(W1, w_all()).await;
    let (a, a1) = building_on_w1(&case).await;
    case.disconnect(W1).await;
    case.connect_reclaiming(W1, w_all()).await;

    case.requeue_unreclaimed_after(Duration::from_secs(599))
        .await;
    assert!(!case.pending(&a).await, "after 2: pending(build:A)");
    case.check("step 2").await;

    case.requeue_unreclaimed_after(Duration::from_secs(601))
        .await;
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Abandoned))],
        "after 3: dj(build:A)"
    );
    assert!(case.pending(&a).await, "after 3: pending(build:A)");
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn w40_second_connection_for_live_worker_id_is_refused_and_first_session_keeps_running_build()
{
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_reclaiming(W1, w_all()).await;
    let (a, _) = building_on_w1(&case).await;

    let (port, _signals) = tokio::sync::mpsc::unbounded_channel();
    let second = case
        .scheduler
        .register_worker(
            W1,
            w_all().caps,
            gradient_pool::ProjectAccess::AllProjects,
            std::sync::Arc::new(port),
            crate::ConnectionFacts {
                reclaims_jobs: true,
                protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
                ..Default::default()
            },
            tokio::sync::mpsc::unbounded_channel().0,
        )
        .await;
    assert!(
        second.is_err(),
        "after 2: the second registration is refused"
    );
    assert_eq!(
        case.active(&a).await.as_deref(),
        Some(W1),
        "after 2: active(build:A)"
    );
    assert!(
        case.scheduler.is_worker_connected(W1).await,
        "after 2: W1 connected"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn w41_held_build_stays_held_when_closing_dispatch_rows_fails_and_next_sweep_requeues_it_after_database_recovers()
 {
    use sea_orm::ConnectionTrait;

    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_reclaiming(W1, w_all()).await;
    let (a, a1) = building_on_w1(&case).await;
    case.disconnect(W1).await;

    let db = case.db.connection();
    db.execute_unprepared(
        "CREATE FUNCTION refuse_row_update() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused'; END $$; \
         CREATE TRIGGER refuse_row_update BEFORE UPDATE ON dispatched_job \
         FOR EACH ROW EXECUTE FUNCTION refuse_row_update();",
    )
    .await
    .expect("the trigger installs");
    case.requeue_unreclaimed_after(Duration::from_secs(600))
        .await;
    assert!(!case.pending(&a).await, "after 2: pending(build:A)");
    assert!(case.tracked(&a).await, "after 2: build:A still held");

    db.execute_unprepared("DROP TRIGGER refuse_row_update ON dispatched_job;")
        .await
        .expect("the trigger drops");
    case.requeue_unreclaimed_after(Duration::from_secs(600))
        .await;
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Abandoned))],
        "after 3: dj(build:A)"
    );
    assert!(case.pending(&a).await, "after 3: pending(build:A)");
    case.check("step 3").await;

    case.finish().await;
}

fn reattached_keys(reclaimed: &Reclaimed) -> Vec<(String, DispatchedJobId)> {
    reclaimed
        .reattached
        .iter()
        .map(|job| (job.job_id.clone(), job.assignment_id))
        .collect()
}

#[tokio::test]
async fn w49_a_worker_moved_to_another_instance_closes_its_first_instance_row() {
    let case = SchedulerCase::start(shape()).await;
    let second = case.second_instance().await;
    case.connect(W1, w_all()).await;

    second.connect(W1, w_all()).await;
    let rows = case.connections(W1).await;
    let [first, moved] = rows.as_slice() else {
        panic!("after 1: worker_connection(W1) has 2 rows, got {rows:?}");
    };
    assert_eq!(
        (
            first.server_instance,
            first.disconnected_at.is_some(),
            first.reason
        ),
        (
            Some(case.scheduler.db.server_instance_id),
            true,
            Some(ConnectionCloseReason::Moved)
        ),
        "after 1: the row on the first instance"
    );
    assert_eq!(
        (moved.server_instance, moved.disconnected_at),
        (Some(second.scheduler.db.server_instance_id), None),
        "after 1: the row on the second instance"
    );
    second.check("step 1").await;

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn w50_stopped_instance_build_requeued_after_hold() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT).one(
        EvaluationId::now_v7(),
        B,
        B_OUT,
    ))
    .await;
    let second = case.second_instance().await;
    case.connect(W2, w_build()).await;
    case.admit_startable_moves().await;
    let first_build = case
        .request_job(W2, JobKind::Build)
        .await
        .expect("after 1: W2 gets a build on the first instance");
    second.connect_reclaiming(W1, w_build()).await;
    second.resync_startable_set().await;
    let second_build = second
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets a build on the second instance");
    let (kept, lost) = (
        first_build.job_id().to_owned(),
        second_build.job_id().to_owned(),
    );
    drain_signals(&case, &[W2]);
    drain_signals(&second, &[W1]);

    second.write_stopped_instance_unlocked().await;
    case.run_dead_instance_pass().await;
    let rows = case.connections(W1).await;
    assert!(
        matches!(rows.as_slice(), [row]
            if row.reason == Some(ConnectionCloseReason::ServerEnded) && row.jobs_held_until.is_some()),
        "after 2: the W1 row of the stopped instance closes and holds its jobs, got {rows:?}"
    );
    assert!(
        case.connections(W2)
            .await
            .iter()
            .all(|row| row.disconnected_at.is_none()),
        "after 2: the W2 row of the running instance stays open"
    );
    case.run_closed_worker_job_pass().await;
    assert_eq!(
        closes(&case.assignments(&lost).await),
        vec![(second_build.assignment_id(), None)],
        "after 2: the held row stays open"
    );

    case.expire_job_holds().await;
    case.run_closed_worker_job_pass().await;
    assert_eq!(
        closes(&case.assignments(&lost).await),
        vec![(
            second_build.assignment_id(),
            Some(DispatchedJobOutcome::Abandoned)
        )],
        "after 3: the row of the stopped instance closes"
    );
    assert_eq!(
        closes(&case.assignments(&kept).await),
        vec![(first_build.assignment_id(), None)],
        "after 3: the row of the running instance stays open"
    );
    let lost_path = if lost == case.key(A).await { A } else { B };
    assert_eq!(
        case.sb(lost_path).await.status,
        BuildStatus::Queued,
        "after 3: the build of the stopped instance is queued again"
    );
    case.check("step 3").await;

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn w51_a_late_disconnect_without_grace_keeps_the_row_another_instance_took_over() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let second = case.second_instance().await;
    case.connect(W1, w_all()).await;
    let (a, a1) = building_on_w1(&case).await;

    second.connect_reclaiming(W1, w_all()).await;
    let reclaimed = second.reclaim(W1, &[a1]).await;
    assert_eq!(
        reattached_keys(&reclaimed),
        vec![(a.clone(), a1)],
        "after 2: the second instance reattaches build:A"
    );
    drain_signals(&second, &[W1]);
    second.check("step 2").await;

    case.disconnect(W1).await;
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, None)],
        "after 3: dj(build:A) stays open on the second instance"
    );
    assert_eq!(
        running(&case.attempts(A).await),
        vec![Some(a1)],
        "after 3: att(A) still Running"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 3: sb(A).status"
    );
    second.check("step 3").await;

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn a_build_with_a_reported_end_is_not_rebuilt_after_its_worker_left() {
    use sea_orm::{ConnectionTrait, TransactionTrait};
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start_with(shape().one(e1, A, A_OUT), |c| {
        c.proto.assignment_reclaim_grace_secs = 1
    })
    .await;
    case.connect(W1, w_all()).await;
    let (a, a1) = building_on_w1(&case).await;
    case.connect(W2, w_all()).await;
    let unapplied_reports = tokio::sync::watch::Sender::new(1_usize);
    case.scheduler
        .set_unapplied_report_count_receiver(W1, unapplied_reports.subscribe());

    let nar_pause = case
        .db
        .connection()
        .begin()
        .await
        .expect("start transaction to pause the NAR commit");
    nar_pause
        .execute_unprepared("LOCK TABLE cached_path IN SHARE MODE")
        .await
        .expect("cached_path table has a lock");
    let nar_committed = std::sync::atomic::AtomicBool::new(false);
    let commit = async {
        case.commit_nar(output_nar(A, A_OUT)).await;
        nar_committed.store(true, std::sync::atomic::Ordering::SeqCst);
    };
    let worker_leaves = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        case.scheduler.release_worker_slot(W1, &a, a1, true).await;
        case.disconnect(W1).await;
        tokio::time::sleep(Duration::from_millis(1400)).await;
        let sweep_finished =
            tokio::time::timeout(Duration::from_secs(3), case.run_closed_worker_job_pass())
                .await
                .is_ok();
        let seen = if sweep_finished {
            case.requeue_unreclaimed_after(Duration::ZERO).await;
            let pending = case.pending(&a).await;
            let assignments = closes(&case.assignments(&a).await);
            let w2_assignment = case.request_job(W2, JobKind::Build).await;
            let paused = !nar_committed.load(std::sync::atomic::Ordering::SeqCst);
            Some((pending, assignments, w2_assignment.is_none(), paused))
        } else {
            None
        };
        nar_pause.rollback().await.expect("table lock released");
        unapplied_reports.send_replace(0);
        seen
    };
    let ((), seen) = tokio::join!(commit, worker_leaves);
    let (pending, assignments, w2_idle, paused) =
        seen.expect("after 2: sweep did not hang trying to requeue the finished build");
    assert!(paused, "after 2: the NAR commit waited for the table lock");
    assert!(!pending, "after 2: build:A is not requeued");
    assert_eq!(
        assignments,
        vec![(a1, None)],
        "after 2: dj(build:A) stays open past the grace"
    );
    assert!(w2_idle, "after 2: idle W2 gets no second assignment");

    case.complete(W1, &a, a1, Vec::new(), 5).await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Completed,
        "after 3: sb(A).status"
    );
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Completed))],
        "after 3: dj(build:A)"
    );
    assert!(
        case.request_job(W2, JobKind::Build).await.is_none(),
        "after 3: W2 gets no second assignment after completion"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn a_finished_build_stays_open_when_its_worker_reconnects() {
    use sea_orm::{ConnectionTrait, TransactionTrait};
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    let (a, a1) = building_on_w1(&case).await;
    let unapplied_reports = tokio::sync::watch::Sender::new(1_usize);
    case.scheduler
        .set_unapplied_report_count_receiver(W1, unapplied_reports.subscribe());

    let nar_pause = case
        .db
        .connection()
        .begin()
        .await
        .expect("start transaction to pause the NAR commit");
    nar_pause
        .execute_unprepared("LOCK TABLE cached_path IN SHARE MODE")
        .await
        .expect("cached_path table has a lock");
    let nar_committed = std::sync::atomic::AtomicBool::new(false);
    let commit = async {
        case.commit_nar(output_nar(A, A_OUT)).await;
        nar_committed.store(true, std::sync::atomic::Ordering::SeqCst);
    };
    let worker_reconnects = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        case.scheduler.release_worker_slot(W1, &a, a1, true).await;
        case.disconnect(W1).await;
        let reconnected = tokio::time::timeout(Duration::from_secs(3), case.connect(W1, w_all()))
            .await
            .is_ok();
        let seen = if reconnected {
            let pending = case.pending(&a).await;
            let assignments = closes(&case.assignments(&a).await);
            let idle_assignment = case.request_job(W1, JobKind::Build).await;
            let paused = !nar_committed.load(std::sync::atomic::Ordering::SeqCst);
            Some((pending, assignments, idle_assignment.is_none(), paused))
        } else {
            None
        };
        nar_pause.rollback().await.expect("table lock released");
        unapplied_reports.send_replace(0);
        seen
    };
    let ((), seen) = tokio::join!(commit, worker_reconnects);
    let (pending, assignments, no_reassignment, paused) =
        seen.expect("after 1: reconnecting worker did not hang requeuing the finished build");
    assert!(paused, "after 1: the NAR commit waited for the table lock");
    assert!(!pending, "after 1: build:A is not requeued");
    assert_eq!(
        assignments,
        vec![(a1, None)],
        "after 1: dj(build:A) stays open after W1 reconnects"
    );
    assert!(
        no_reassignment,
        "after 1: reconnected W1 does not get a second assignment"
    );

    case.complete(W1, &a, a1, Vec::new(), 5).await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Completed,
        "after 2: sb(A).status"
    );
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Completed))],
        "after 2: dj(build:A)"
    );
    case.check("step 2").await;

    case.finish().await;
}

async fn building_on_w1(case: &SchedulerCase) -> (String, DispatchedJobId) {
    let a = case.key(A).await;
    case.admit_startable_moves().await;
    let a1 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A")
        .assignment_id();
    case.report_building(W1, &a).await;
    drain_signals(case, &[W1]);
    case.check("step 1").await;
    (a, a1)
}

async fn only_a_network_worker_gets(seed: Shape) {
    let case = SchedulerCase::start(seed).await;
    case.connect(W1, w_build()).await;
    case.connect(W2, w_network_build()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    case.check("step 1").await;

    let nothing = case.request_job(W1, JobKind::Build).await;
    assert!(nothing.is_none(), "after 2: W1 gets nothing");
    assert!(case.pending(&a).await, "after 2: pending(build:A)");
    case.check("step 2").await;

    let job = case
        .request_job(W2, JobKind::Build)
        .await
        .expect("after 3: W2 gets build:A");
    assert_eq!(job.job_id(), a, "after 3: result.job_id");
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn an_admin_drain_reaches_the_worker_outlives_a_reconnect_and_can_be_cancelled() {
    let case = SchedulerCase::start(shape().two(EvaluationId::now_v7())).await;
    case.connect(W1, w_all().slots(2)).await;
    case.admit_startable_moves().await;
    drain_signals(&case, &[W1]);

    assert!(
        case.scheduler
            .mark_worker_draining_by_admin(W1)
            .await
            .expect("the drain is stored")
    );
    assert_eq!(case.signals(W1), vec![SessionSignal::Draining]);
    assert!(case.request_job(W1, JobKind::Build).await.is_none());

    case.disconnect(W1).await;
    case.connect(W1, w_all().slots(2)).await;
    assert!(case.signals(W1).contains(&SessionSignal::Draining));
    assert!(case.request_job(W1, JobKind::Build).await.is_none());

    assert!(
        case.scheduler
            .cancel_worker_admin_drain(W1)
            .await
            .expect("the drain is removed")
    );
    assert!(case.signals(W1).contains(&SessionSignal::DrainCancelled));
    assert!(case.request_job(W1, JobKind::Build).await.is_some());

    case.disconnect(W1).await;
    case.connect(W1, w_all().slots(2)).await;
    assert!(!case.signals(W1).contains(&SessionSignal::Draining));
    case.finish().await;
}

#[tokio::test]
async fn an_admin_drain_and_an_access_recheck_reach_a_worker_of_another_instance_and_the_drain_outlives_a_restart()
 {
    let case = SchedulerCase::start(shape().two(EvaluationId::now_v7())).await;
    let second = case.second_instance().await;
    second.connect(W2, w_all().slots(2)).await;
    case.admit_startable_moves().await;
    second.resync_startable_set().await;
    drain_signals(&second, &[W2]);

    assert!(
        case.scheduler
            .mark_worker_draining_by_admin(W2)
            .await
            .expect("the drain is stored"),
        "a worker of another instance counts as connected"
    );
    case.scheduler.request_reauth(W2).await;
    assert!(second.signals(W2).is_empty());
    second
        .scheduler
        .apply_worker_commands()
        .await
        .expect("the holding instance applies the commands");
    let signals = second.signals(W2);
    assert!(
        signals.contains(&SessionSignal::Draining) && signals.contains(&SessionSignal::Reauth),
        "{signals:?}"
    );
    assert!(second.request_job(W2, JobKind::Build).await.is_none());

    let restarted = case.second_instance().await;
    restarted
        .scheduler
        .apply_worker_commands()
        .await
        .expect("a restarted instance loads the drains");
    assert!(restarted.scheduler.drained_workers.contains(W2));
    restarted.finish().await;

    assert!(
        case.scheduler
            .cancel_worker_admin_drain(W2)
            .await
            .expect("the drain is removed")
    );
    second
        .scheduler
        .apply_worker_commands()
        .await
        .expect("the holding instance applies the cancel");
    assert!(second.signals(W2).contains(&SessionSignal::DrainCancelled));
    assert!(second.request_job(W2, JobKind::Build).await.is_some());

    second.finish().await;
    case.finish().await;
}

async fn request_running_build(case: &SchedulerCase, worker: &str) -> (String, DispatchedJobId) {
    let assignment = case
        .request_job(worker, JobKind::Build)
        .await
        .unwrap_or_else(|| panic!("{worker} gets a build job"));
    let key = assignment.job_id().to_owned();
    case.report_building(worker, &key).await;
    (key, assignment.assignment_id())
}

async fn remove_worker_as_session(case: &SchedulerCase, worker: &str) {
    case.db
        .execute(&format!(
            "DELETE FROM proxy_added_workers WHERE worker_id = '{worker}'"
        ))
        .await;
    case.scheduler
        .remove_worker(worker)
        .await
        .expect("the worker is removed");
}

#[tokio::test]
async fn a_proxy_session_never_gets_a_job() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT).evalq(e2)).await;
    case.connect_proxy_session(PROXY).await;
    case.admit_startable_moves().await;
    case.assign_queued_evals().await;
    assert!(case.pending(&eval_key(e2)).await, "after 1: pending");

    for kind in [JobKind::Build, JobKind::Flake, JobKind::Exec] {
        case.limit_above_used_returns_none(PROXY, kind).await;
    }
    let (workers, _, _) = case
        .scheduler
        .metrics_snapshot()
        .await
        .expect("the scheduler counts");
    assert_eq!(workers, 0, "after 2: connected workers");

    case.connect_added_worker(W1, PROXY, w_all()).await;
    assert!(
        case.request_job(W1, JobKind::Build).await.is_some(),
        "after 3: W1 gets build:A"
    );
    assert!(
        case.request_job(W1, JobKind::Flake).await.is_some(),
        "after 3: W1 gets eval:E2"
    );
    case.finish().await;
}

#[tokio::test]
async fn the_connection_of_an_added_worker_stores_its_proxy_and_display_name() {
    let case = SchedulerCase::start(shape()).await;
    case.connect_proxy_session(PROXY).await;
    case.connect_added_worker(W1, PROXY, w_all()).await;

    let proxy_and_name = |rows: Vec<gradient_entity::worker_connection::Model>| {
        rows.into_iter()
            .map(|row| (row.proxy_worker_id, row.display_name))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        proxy_and_name(case.connections(W1).await),
        vec![(Some(PROXY.to_owned()), Some("VM w1".to_owned()))]
    );
    assert_eq!(
        proxy_and_name(case.connections(PROXY).await),
        vec![(None, None)]
    );
    case.finish().await;
}

#[tokio::test]
async fn a_worker_that_left_the_list_of_its_proxy_cannot_register() {
    let case = SchedulerCase::start(shape()).await;
    case.connect_added_worker(W1, PROXY, w_all()).await;
    case.connect_added_worker(W2, "other-proxy", w_all()).await;
    case.disconnect(W1).await;
    case.disconnect(W2).await;
    case.db
        .execute(&format!(
            "DELETE FROM proxy_added_workers WHERE worker_id = '{W1}'"
        ))
        .await;

    for worker in [W1, W2] {
        let refused = case
            .try_register_added_worker(worker, PROXY, w_all())
            .await
            .err()
            .unwrap_or_else(|| panic!("{worker} is refused"));
        assert_eq!(
            refused.downcast_ref::<Rejection>(),
            Some(&Rejection::WorkerDeactivated),
            "{worker}: {refused:#}"
        );
        assert!(
            !case
                .scheduler
                .is_worker_connected_anywhere(worker)
                .await
                .expect("the connections are readable"),
            "{worker} has no open connection"
        );
    }
    case.finish().await;
}

#[tokio::test]
async fn jobs_of_a_lost_added_worker_wait_two_minutes() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_proxy_session(PROXY).await;
    case.connect_added_worker(W1, PROXY, w_all()).await;
    let (a, a1) = building_on_w1(&case).await;
    case.disconnect(W1).await;

    case.requeue_unreclaimed_after(Duration::from_secs(100))
        .await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 100 s: sb(A).status"
    );
    case.check("100 s").await;

    case.requeue_unreclaimed_after(Duration::from_secs(121))
        .await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 121 s: sb(A).status"
    );
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, Some(DispatchedJobOutcome::Abandoned))],
        "after 121 s: dj(build:A)"
    );
    case.finish().await;
}

#[tokio::test]
async fn jobs_of_a_removed_worker_are_queued_at_once() {
    let case = SchedulerCase::start(shape().two(EvaluationId::now_v7()).one(
        EvaluationId::now_v7(),
        C,
        C_OUT,
    ))
    .await;
    let second = case.second_instance().await;
    case.connect_proxy_session(PROXY).await;
    case.connect_added_worker(W1, PROXY, w_all()).await;
    case.connect_added_worker(W2, PROXY, w_all()).await;
    second.connect_added_worker(W3, PROXY, w_all()).await;
    case.admit_startable_moves().await;
    let (connected, _) = request_running_build(&case, W1).await;
    let (held, _) = request_running_build(&case, W2).await;
    second.resync_startable_set().await;
    let (on_second_instance, _) = request_running_build(&second, W3).await;
    case.disconnect(W2).await;
    drain_signals(&case, &[W1]);
    drain_signals(&second, &[W3]);

    remove_worker_as_session(&case, W1).await;
    assert!(case.open_assignment(&connected).await.is_none());
    assert!(case.pending(&connected).await, "after 1: the build of W1");
    assert!(case.signals(W1).contains(&SessionSignal::Reauth));

    remove_worker_as_session(&case, W2).await;
    assert!(case.open_assignment(&held).await.is_none());
    assert!(case.pending(&held).await, "after 2: the build of W2");

    remove_worker_as_session(&case, W3).await;
    second
        .scheduler
        .apply_worker_commands()
        .await
        .expect("the instance of W3 applies the commands");
    assert!(case.open_assignment(&on_second_instance).await.is_none());
    assert!(
        second.pending(&on_second_instance).await,
        "after 3: the build of W3"
    );
    assert!(second.signals(W3).contains(&SessionSignal::Reauth));

    for path in [A, B, C] {
        assert_eq!(
            case.sb(path).await.status,
            BuildStatus::Queued,
            "after 3: sb({path}).status"
        );
    }
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn a_removed_worker_does_not_count_as_a_worker_loss_of_the_build() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(lost_workers(shape().one(e1, A, A_OUT), 9)).await;
    case.connect_proxy_session(PROXY).await;
    case.connect_added_worker(W1, PROXY, w_all()).await;
    building_on_w1(&case).await;

    remove_worker_as_session(&case, W1).await;

    let attempts = verdicts(&case.attempts(A).await);
    assert_eq!(attempts.len(), 10);
    assert_eq!(attempts.last(), Some(&(AttemptOutcome::Aborted, None)));
    assert_eq!(case.sb(A).await.status, BuildStatus::Queued);
    assert_eq!(case.evaluation(e1).await.status, EvaluationStatus::Building);
    case.finish().await;
}

#[tokio::test]
async fn a_worker_that_disconnected_before_proxy_removal_counts_as_the_tenth_worker_loss() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(lost_workers(shape().one(e1, A, A_OUT), 9)).await;
    case.connect_proxy_session(PROXY).await;
    case.connect_added_worker(W1, PROXY, w_all()).await;
    building_on_w1(&case).await;
    case.disconnect(W1).await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 1: the build is held for W1"
    );

    remove_worker_as_session(&case, W1).await;

    let attempts = verdicts(&case.attempts(A).await);
    assert_eq!(attempts.len(), 10);
    assert_eq!(
        attempts.last(),
        Some(&(
            AttemptOutcome::Failed,
            Some(AttemptFailureReason::WorkerLost)
        ))
    );
    assert_eq!(case.sb(A).await.status, BuildStatus::FailedPermanent);
    assert_eq!(case.evaluation(e1).await.status, EvaluationStatus::Failed);
    case.finish().await;
}

#[tokio::test]
async fn added_workers_are_removed_two_minutes_after_the_last_connection_of_their_proxy() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_proxy_session(PROXY).await;
    case.connect_added_worker(W1, PROXY, w_all()).await;
    let (a, _) = building_on_w1(&case).await;
    case.disconnect(PROXY).await;

    for (seconds, status) in [(110, BuildStatus::Building), (121, BuildStatus::Queued)] {
        case.db
            .execute(&format!(
                "UPDATE worker_connection SET disconnected_at = \
                 now() AT TIME ZONE 'UTC' - interval '{seconds} seconds' \
                 WHERE worker_id = '{PROXY}'"
            ))
            .await;
        case.scheduler
            .apply_worker_commands()
            .await
            .expect("the commands are applied");
        assert_eq!(case.sb(A).await.status, status, "after {seconds} s");
    }
    assert!(case.pending(&a).await);
    assert!(case.signals(W1).contains(&SessionSignal::Reauth));
    case.finish().await;
}

#[tokio::test]
async fn draining_a_proxy_drains_present_and_later_workers() {
    let case = SchedulerCase::start(shape().two(EvaluationId::now_v7())).await;
    let second = case.second_instance().await;
    case.connect_proxy_session(PROXY).await;
    case.connect_added_worker(W1, PROXY, w_all()).await;
    second.connect_added_worker(W3, PROXY, w_all()).await;
    case.admit_startable_moves().await;
    second.resync_startable_set().await;
    drain_signals(&case, &[W1]);
    drain_signals(&second, &[W3]);

    case.scheduler
        .mark_worker_draining_by_admin(PROXY)
        .await
        .expect("the drain is stored");
    case.connect_added_worker(W2, PROXY, w_all()).await;
    second
        .scheduler
        .apply_worker_commands()
        .await
        .expect("the second instance applies the drain");
    for (instance, worker) in [(&case, W1), (&case, W2), (&second, W3)] {
        assert!(
            instance.signals(worker).contains(&SessionSignal::Draining),
            "after 1: {worker}"
        );
        assert!(
            instance.request_job(worker, JobKind::Build).await.is_none(),
            "after 1: {worker} gets no job"
        );
    }

    case.scheduler
        .mark_worker_draining_by_admin(W2)
        .await
        .expect("the drain of W2 is stored");
    case.scheduler
        .cancel_worker_admin_drain(PROXY)
        .await
        .expect("the drain of the proxy is removed");
    assert!(case.signals(W1).contains(&SessionSignal::DrainCancelled));
    assert!(case.request_job(W1, JobKind::Build).await.is_some());
    assert!(!case.signals(W2).contains(&SessionSignal::DrainCancelled));
    assert!(
        case.request_job(W2, JobKind::Build).await.is_none(),
        "after 2: W2 keeps its own drain"
    );
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn removing_a_worker_deletes_its_drain() {
    let case = SchedulerCase::start(shape()).await;
    case.connect_proxy_session(PROXY).await;
    case.connect_added_worker(W1, PROXY, w_all()).await;
    case.scheduler
        .mark_worker_draining_by_admin(W1)
        .await
        .expect("the drain is stored");
    assert!(case.scheduler.drained_workers.contains(W1));

    remove_worker_as_session(&case, W1).await;

    let drained =
        gradient_db::cross_instance_worker_commands::load_drained_worker_ids(&case.db.connection())
            .await
            .expect("the drained workers load");
    assert!(drained.is_empty(), "{drained:?}");
    assert!(!case.scheduler.drained_workers.contains(W1));
    case.finish().await;
}

#[tokio::test]
async fn a_drained_worker_removed_with_an_unapplied_report_gets_no_new_job() {
    let case = SchedulerCase::start(shape().two(EvaluationId::now_v7())).await;
    case.connect_proxy_session(PROXY).await;
    case.connect_added_worker(W1, PROXY, w_all().slots(2)).await;
    case.admit_startable_moves().await;
    let builds = [
        request_running_build(&case, W1).await,
        request_running_build(&case, W1).await,
    ];
    let (a, b) = (case.key(A).await, case.key(B).await);
    let a1 = builds
        .iter()
        .find_map(|(key, assignment)| (*key == a).then_some(*assignment))
        .expect("W1 builds A");
    let unapplied_reports = tokio::sync::watch::Sender::new(1_usize);
    case.scheduler
        .set_unapplied_report_count_receiver(W1, unapplied_reports.subscribe());
    case.commit_nar(output_nar(A, A_OUT)).await;
    case.scheduler.release_worker_slot(W1, &a, a1, true).await;
    case.scheduler
        .mark_worker_draining_by_admin(W1)
        .await
        .expect("the drain is stored");
    drain_signals(&case, &[W1]);

    remove_worker_as_session(&case, W1).await;

    assert!(case.pending(&b).await, "after 1: build:B is queued at once");
    assert!(case.open_assignment(&b).await.is_none());
    assert!(!case.pending(&a).await, "after 1: build:A is not requeued");
    assert_eq!(
        closes(&case.assignments(&a).await),
        vec![(a1, None)],
        "after 1: dj(build:A) waits for its report"
    );
    assert!(!case.signals(W1).contains(&SessionSignal::DrainCancelled));
    assert!(
        case.request_job(W1, JobKind::Build).await.is_none(),
        "after 1: W1 gets no job"
    );

    unapplied_reports.send_replace(0);
    case.complete(W1, &a, a1, Vec::new(), 5).await;
    assert_eq!(case.sb(A).await.status, BuildStatus::Completed);
    case.finish().await;
}

#[tokio::test]
async fn a_worker_listed_again_before_its_removal_keeps_its_job() {
    let case = SchedulerCase::start(shape().two(EvaluationId::now_v7())).await;
    case.connect_proxy_session(PROXY).await;
    case.connect_added_worker(W1, PROXY, w_all()).await;
    case.connect_added_worker(W2, PROXY, w_all()).await;
    case.admit_startable_moves().await;
    let (listed, _) = request_running_build(&case, W1).await;
    let (unlisted, _) = request_running_build(&case, W2).await;
    drain_signals(&case, &[W1, W2]);
    case.db
        .execute(&format!(
            "DELETE FROM proxy_added_workers WHERE worker_id = '{W2}'"
        ))
        .await;

    case.scheduler
        .remove_worker_missing_from_proxy(vec![W1.to_owned(), W2.to_owned()])
        .await
        .expect("the workers are removed");

    assert!(case.open_assignment(&listed).await.is_some());
    assert!(!case.signals(W1).contains(&SessionSignal::Reauth));
    assert!(case.pending(&unlisted).await);
    assert!(case.signals(W2).contains(&SessionSignal::Reauth));
    case.finish().await;
}

#[tokio::test]
async fn a_removed_worker_stays_drained_after_its_drain_row_is_deleted() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_proxy_session(PROXY).await;
    case.connect_added_worker(W1, PROXY, w_all()).await;
    case.admit_startable_moves().await;
    case.scheduler
        .mark_worker_draining_by_admin(W1)
        .await
        .expect("the drain is stored");
    drain_signals(&case, &[W1]);
    for table in ["proxy_added_workers", "drained_worker"] {
        case.db
            .execute(&format!("DELETE FROM {table} WHERE worker_id = '{W1}'"))
            .await;
    }

    case.scheduler
        .sync_worker_drain_state()
        .await
        .expect("the drains are read");

    assert!(!case.signals(W1).contains(&SessionSignal::DrainCancelled));
    assert!(case.request_job(W1, JobKind::Build).await.is_none());
    case.finish().await;
}

#[tokio::test]
async fn a_drain_cancelled_while_its_worker_registers_is_removed_from_the_worker() {
    let case = SchedulerCase::start(shape().two(EvaluationId::now_v7())).await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    case.admit_startable_moves().await;
    case.scheduler
        .mark_connected_worker_draining_by_admin(W1)
        .await;
    case.draining(W2).await;
    drain_signals(&case, &[W1, W2]);

    case.scheduler
        .apply_worker_commands()
        .await
        .expect("the commands are applied");

    assert!(case.signals(W1).contains(&SessionSignal::DrainCancelled));
    assert!(case.request_job(W1, JobKind::Build).await.is_some());
    assert!(!case.signals(W2).contains(&SessionSignal::DrainCancelled));
    assert!(
        case.request_job(W2, JobKind::Build).await.is_none(),
        "W2 keeps the drain it asked for itself"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_removed_worker_does_not_count_as_a_worker_loss_of_the_exec_job() {
    let case = queue_job_with_nine_lost_attempts().await;
    case.connect_proxy_session(PROXY).await;
    case.connect_added_worker(W1, PROXY, w_exec(inventory()))
        .await;
    request_exec_job_expect_some(&case, W1).await;

    remove_worker_as_session(&case, W1).await;

    assert_eq!(
        read_job_status_and_last_attempt(&case).await,
        (
            ExecJobStatus::Queued,
            10,
            Some("the proxy removed the worker running the job".to_owned())
        ),
        "after 1: the removal"
    );

    case.connect(W2, w_exec(inventory())).await;
    request_exec_job_expect_some(&case, W2).await;
    case.disconnect(W2).await;
    assert_eq!(
        read_job_status_and_last_attempt(&case).await,
        (
            ExecJobStatus::Failed,
            11,
            Some("the worker running the job was lost".to_owned())
        ),
        "after 2: the tenth loss"
    );
    case.finish().await;
}

#[tokio::test]
async fn exec_job_fails_when_disconnect_before_proxy_removal_is_tenth_worker_loss() {
    let case = queue_job_with_nine_lost_attempts().await;
    case.connect_proxy_session(PROXY).await;
    case.connect_added_worker(W1, PROXY, w_exec(inventory()))
        .await;
    request_exec_job_expect_some(&case, W1).await;
    case.disconnect(W1).await;

    remove_worker_as_session(&case, W1).await;

    assert_eq!(
        read_job_status_and_last_attempt(&case).await,
        (
            ExecJobStatus::Failed,
            10,
            Some("the worker running the job was lost".to_owned())
        )
    );
    case.finish().await;
}

#[tokio::test]
async fn a_removed_worker_does_not_count_as_a_dispatch_of_the_evaluation() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(closed_eval_rows(shape().evalq(e1), 7)).await;
    let key = eval_key(e1);
    case.connect_proxy_session(PROXY).await;
    case.connect_added_worker(W1, PROXY, w_all()).await;
    case.evalrun(W1, e1).await;
    case.report_status(W1, &key, EvaluationStatus::Fetching)
        .await;

    remove_worker_as_session(&case, W1).await;
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Waiting,
        "after 1: the removal"
    );

    case.connect(W2, w_all()).await;
    case.refresh_waiting_state().await;
    case.evalrun(W2, e1).await;
    case.report_status(W2, &key, EvaluationStatus::Fetching)
        .await;
    case.disconnect(W2).await;
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Failed,
        "after 2: the tenth dispatch"
    );
    case.finish().await;
}

async fn start_evaluation_after_worker_removal(
    seed: Shape,
    evaluation: EvaluationId,
) -> SchedulerCase {
    let case = SchedulerCase::start(seed).await;
    case.connect_proxy_session(PROXY).await;
    case.connect_added_worker(W1, PROXY, w_all()).await;
    case.evalrun(W1, evaluation).await;
    remove_worker_as_session(&case, W1).await;
    case.connect(W2, w_all()).await;
    case.refresh_waiting_state().await;
    case.evalrun(W2, evaluation).await;
    case
}

#[tokio::test]
async fn late_input_and_statistics_from_a_removed_worker_are_ignored() {
    let e1 = EvaluationId::now_v7();
    let case = start_evaluation_after_worker_removal(shape().evalq(e1), e1).await;
    let key = eval_key(e1);

    for (worker, applied) in [(W1, 0), (W2, 1)] {
        case.scheduler
            .record_eval_metrics(worker, &key, EvalStatsReport::default())
            .await
            .expect("the statistics are handled");
        case.scheduler
            .handle_input_request(worker, &key, "r1".to_owned(), SSH_REQUEST.to_owned())
            .await
            .expect("the input request is handled");
        assert_eq!(
            case.db.rows::<eval_cost_report::Entity>().await.len(),
            applied,
            "statistics of {worker}"
        );
        assert_eq!(case.input_waits(), applied, "input request of {worker}");
    }
    case.finish().await;
}

#[tokio::test]
async fn late_evaluation_reports_from_a_removed_worker_are_ignored() {
    let e1 = EvaluationId::now_v7();
    let case = start_evaluation_after_worker_removal(shape().evalq(e1), e1).await;
    let key = eval_key(e1);

    let shard = take_planned_shard(&case, e1).await;
    let reported = upload_evaluated_derivation(&case, &key).await;
    let status_before = case.evaluation(e1).await.status;
    assert_ne!(status_before, EvaluationStatus::EvaluatingDerivation);

    for (worker, applied) in [(W1, false), (W2, true)] {
        let scheduler = &case.scheduler;
        for status in [
            EvaluationStatus::Fetching,
            EvaluationStatus::EvaluatingFlake,
            EvaluationStatus::EvaluatingDerivation,
        ] {
            scheduler
                .handle_eval_status_update(worker, &key, status)
                .await
                .unwrap();
        }
        scheduler
            .persist_fetch_result(worker, &key, Some(FLAKE_SOURCE.to_owned()), false, vec![])
            .await
            .unwrap();
        send_evaluation_result(&case, worker, &key, &reported)
            .await
            .expect("the evaluation result is handled");
        send_finished_shard_report(&case, worker, &key, &shard).await;

        let evaluation = case.evaluation(e1).await;
        let expected_status = if applied {
            EvaluationStatus::EvaluatingDerivation
        } else {
            status_before
        };
        assert_eq!(evaluation.status, expected_status, "status of {worker}");
        assert_eq!(
            evaluation.flake_source,
            applied.then(|| FLAKE_SOURCE.to_owned()),
            "fetch result of {worker}"
        );
        assert_eq!(
            case.db.rows::<derivation::Entity>().await.len(),
            usize::from(applied),
            "evaluation result of {worker}"
        );
        let shard_states: Vec<_> = case
            .db
            .rows::<eval_shard::Entity>()
            .await
            .iter()
            .map(|row| row.state)
            .collect();
        let expected_shard = if applied {
            EvalShardState::Done
        } else {
            EvalShardState::Running
        };
        assert_eq!(shard_states, [expected_shard], "shard report of {worker}");
    }
    case.finish().await;
}

#[tokio::test]
async fn a_refused_result_from_a_removed_worker_does_not_fail_the_evaluation() {
    let e1 = EvaluationId::now_v7();
    let case = start_evaluation_after_worker_removal(shape().evalq(e1), e1).await;
    let key = eval_key(e1);

    for (worker, failed) in [(W1, false), (W2, true)] {
        case.scheduler
            .mark_evaluation_failed_for_refused_message(worker, &key, "too large")
            .await
            .expect("the refused result is handled");
        assert_eq!(
            case.evaluation(e1).await.status == EvaluationStatus::Failed,
            failed,
            "refused result of {worker}"
        );
    }
    case.finish().await;
}

#[tokio::test]
async fn a_refused_result_fails_the_evaluation_at_the_job_end_after_a_failed_status_write() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = eval_key(e1);
    let assignment = case.evalrun(W1, e1).await;
    case.advance_evaluation(W1, &key, EvaluationStatus::EvaluatingDerivation)
        .await;

    case.db
        .execute(
            "ALTER TABLE evaluation ADD CONSTRAINT refuse_failed CHECK (status <> 6) NOT VALID",
        )
        .await;
    case.scheduler
        .mark_evaluation_failed_for_refused_message(W1, &key, "too large")
        .await
        .expect_err("the constraint refuses the status");
    assert_ne!(case.evaluation(e1).await.status, EvaluationStatus::Failed);
    case.db
        .execute("ALTER TABLE evaluation DROP CONSTRAINT refuse_failed")
        .await;
    case.complete(W1, &key, assignment, Vec::new(), 0).await;

    assert_eq!(case.evaluation(e1).await.status, EvaluationStatus::Failed);
    case.signals(W1);
    case.finish().await;
}

#[tokio::test]
async fn evaluation_result_and_finished_shard_are_applied_while_core_restarts() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = eval_key(e1);
    let a1 = case.evalrun(W1, e1).await;
    case.advance_evaluation(W1, &key, EvaluationStatus::EvaluatingDerivation)
        .await;
    let first = take_planned_shard(&case, e1).await;
    let second = take_planned_shard(&case, e1).await;
    let uploaded = upload_evaluated_derivation(&case, &key).await;
    let inline = drv_file(B, B_OUT);
    let inline = with_inline_bytes(&inline, &inline.text);

    case.stop_core().await;
    send_evaluation_result(&case, W1, &key, &uploaded)
        .await
        .expect("the result is applied without a core");
    send_finished_shard_report(&case, W1, &key, &first).await;
    case.start_core().await;
    send_evaluation_result(&case, W1, &key, &inline)
        .await
        .expect("the result is applied before the worker is back");
    send_finished_shard_report(&case, W1, &key, &second).await;
    case.reattach(W1, &[(&key, a1)]).await;

    assert_eq!(case.db.rows::<derivation::Entity>().await.len(), 2);
    eval_shards::requeue_shards_of(&case.db.connection(), e1, &key, &[])
        .await
        .expect("the shards that the job no longer holds are queued again");
    assert_eq!(
        shard_states_and_attempts(&case).await,
        [(EvalShardState::Done, 0), (EvalShardState::Done, 0)]
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::EvaluatingDerivation
    );
    case.finish().await;
}

#[tokio::test]
async fn shard_and_evaluation_run_again_when_core_restart_and_database_error_lose_result() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1)).await;
    let key = eval_key(e1);
    let a1 = case.evalrun(W1, e1).await;
    case.advance_evaluation(W1, &key, EvaluationStatus::EvaluatingDerivation)
        .await;
    let shard = take_planned_shard(&case, e1).await;
    let uploaded = upload_evaluated_derivation(&case, &key).await;

    case.stop_core().await;
    case.db
        .execute("ALTER TABLE dispatched_job RENAME TO hidden_dispatched_job")
        .await;
    send_evaluation_result(&case, W1, &key, &uploaded)
        .await
        .expect_err("the assignment of W1 can't be read");
    case.scheduler.record_dropped_result(W1, &key);
    case.db
        .execute("ALTER TABLE hidden_dispatched_job RENAME TO dispatched_job")
        .await;
    send_finished_shard_report(&case, W1, &key, &shard).await;
    case.start_core().await;
    case.reattach(W1, &[(&key, a1)]).await;

    eval_shards::requeue_shards_of(&case.db.connection(), e1, &key, &[])
        .await
        .expect("the shard that the job no longer holds is queued again");
    assert_eq!(
        shard_states_and_attempts(&case).await,
        [(EvalShardState::Queued, 1)]
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::EvaluatingDerivation
    );

    case.complete(W1, &key, a1, Vec::new(), 0).await;
    assert_eq!(case.evaluation(e1).await.status, EvaluationStatus::Queued);
    assert_eq!(
        case.assignment_outcomes(&key).await,
        [(a1, Some(DispatchedJobOutcome::Failed))]
    );
    assert!(
        !case
            .scheduler
            .shards_taken_after_drop
            .has_dropped_for_job(&key)
    );
    case.finish().await;
}

#[tokio::test]
async fn dropped_result_record_is_removed_when_the_job_is_queued_again_or_its_evaluation_is_aborted()
 {
    for aborted in [false, true] {
        let e1 = EvaluationId::now_v7();
        let case = SchedulerCase::start(shape().evalq(e1)).await;
        let key = eval_key(e1);
        let records = &case.scheduler.shards_taken_after_drop;
        case.evalrun(W1, e1).await;
        records.record_dropped_result(W1, &key);

        case.assign_queued_evals().await;
        assert!(records.has_dropped_result(W1, &key));

        if aborted {
            case.abort_evaluation(e1).await;
        }
        case.disconnect(W1).await;
        case.assign_queued_evals().await;

        assert!(!records.has_dropped_for_job(&key), "aborted: {aborted}");
        case.finish().await;
    }
}

#[tokio::test]
async fn removed_worker_result_and_shard_report_are_ignored_after_core_restart() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1)).await;
    let key = eval_key(e1);
    case.connect_proxy_session(PROXY).await;
    case.connect_added_worker(W1, PROXY, w_all()).await;
    case.evalrun(W1, e1).await;
    let shard = take_planned_shard(&case, e1).await;
    let uploaded = upload_evaluated_derivation(&case, &key).await;
    remove_worker_as_session(&case, W1).await;
    case.respawn_core().await;
    let status_before = case.evaluation(e1).await.status;

    send_evaluation_result(&case, W1, &key, &uploaded)
        .await
        .expect("the result of the removed worker is ignored");
    send_finished_shard_report(&case, W1, &key, &shard).await;

    assert!(case.db.rows::<derivation::Entity>().await.is_empty());
    assert_eq!(
        shard_states_and_attempts(&case).await,
        [(EvalShardState::Running, 0)]
    );
    assert_eq!(case.evaluation(e1).await.status, status_before);

    case.connect(W2, w_all()).await;
    case.refresh_waiting_state().await;
    case.evalrun(W2, e1).await;
    case.finish().await;
}

async fn shard_states_and_attempts(case: &SchedulerCase) -> Vec<(EvalShardState, i16)> {
    case.db
        .rows::<eval_shard::Entity>()
        .await
        .iter()
        .map(|shard| (shard.state, shard.attempts))
        .collect()
}

async fn upload_evaluated_derivation(case: &SchedulerCase, key: &str) -> DiscoveredDerivation {
    case.upload_drv(
        key,
        &with_attr(with_output(drv(A, &[]), A_OUT), &attr_of(A)),
    )
    .await
}

async fn send_evaluation_result(
    case: &SchedulerCase,
    worker: &str,
    key: &str,
    derivation: &DiscoveredDerivation,
) -> anyhow::Result<()> {
    case.scheduler
        .handle_eval_result(worker, key, vec![derivation.clone()], vec![], vec![])
        .await
}

#[tokio::test]
async fn removed_worker_report_ignored_when_other_instance_evaluates() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1)).await;
    let second = case.second_instance().await;
    let key = eval_key(e1);
    case.connect_proxy_session(PROXY).await;
    case.connect_added_worker(W1, PROXY, w_all()).await;
    case.evalrun(W1, e1).await;
    remove_worker_as_session(&case, W1).await;
    second.connect(W2, w_all()).await;
    second.refresh_waiting_state().await;
    second.evalrun(W2, e1).await;
    case.respawn_core().await;
    assert!(!case.pending(&key).await);
    let shard = take_planned_shard(&case, e1).await;

    send_finished_shard_report(&case, W1, &key, &shard).await;
    assert_eq!(
        case.db.rows::<eval_shard::Entity>().await[0].state,
        EvalShardState::Running
    );
    send_finished_shard_report(&second, W2, &key, &shard).await;
    assert_eq!(
        case.db.rows::<eval_shard::Entity>().await[0].state,
        EvalShardState::Done
    );
    drain_signals(&second, &[W2]);
    second.finish().await;
    case.finish().await;
}

async fn take_planned_shard(case: &SchedulerCase, evaluation: EvaluationId) -> eval_shard::Model {
    let connection = case.db.connection();
    let planned = NewShard {
        pattern: "packages.*".to_owned(),
        ..NewShard::default()
    };
    eval_shards::insert_shards(&connection, evaluation, &[planned], None)
        .await
        .expect("the shard is planned");
    eval_shards::take_shard(&connection, evaluation, &eval_key(evaluation))
        .await
        .expect("the shard is taken")
        .expect("a planned shard is queued")
}

async fn send_finished_shard_report(
    case: &SchedulerCase,
    worker: &str,
    key: &str,
    shard: &eval_shard::Model,
) {
    let finished = FinishedShard {
        id: shard.id.to_string(),
        deferred: Vec::new(),
    };
    case.scheduler
        .mark_shard_done_and_insert_deferred_shards(worker, key, finished)
        .await
        .expect("the shard report is handled");
}

#[tokio::test]
async fn late_removed_worker_reports_ignored() {
    const MESSAGE: &str = "reported by the evaluator";
    let e1 = EvaluationId::now_v7();
    let seed = shape()
        .evalq(e1)
        .input_update("c0", "nix flake update", &["nixpkgs*"], true)
        .evaluation_kind(EvaluationKind::InputUpdate)
        .flake_update_pull_request(&["nixpkgs"])
        .startable(A, A_OUT);
    let case = start_evaluation_after_worker_removal(seed, e1).await;
    let key = eval_key(e1);

    for (worker, applied) in [(W1, false), (W2, true)] {
        let scheduler = &case.scheduler;
        scheduler
            .persist_input_update_result(worker, &key, "{...}".to_owned(), Vec::new())
            .await
            .unwrap();
        scheduler
            .persist_input_update_expansion(worker, &key, vec!["nixpkgs".to_owned()])
            .await
            .unwrap();
        let source = FlakeInputSourceWire {
            name: "nixpkgs".to_owned(),
            repository_url: "https://github.com/NixOS/nixpkgs".to_owned(),
            branch: None,
        };
        scheduler
            .persist_flake_input_sources(worker, &key, vec![source])
            .await
            .unwrap();
        case.report_eval_message(worker, &key, EvalMessageLevel::Warning, "eval", MESSAGE)
            .await;
        scheduler
            .handle_import_request(worker, &key, e1, "r1".to_owned(), vec![drv_path(A)])
            .await
            .expect("the import request is handled");

        let update = case.input_update(e1).await.expect("the input update of E1");
        let messages = case.messages(e1).await;
        let effects = [
            ("input update result", update.candidate_lock.is_some()),
            ("input update expansion", case.evaluations().await.len() > 1),
            (
                "flake input sources",
                !case
                    .db
                    .rows::<task_flake_input_source::Entity>()
                    .await
                    .is_empty(),
            ),
            (
                "evaluation message",
                messages.iter().any(|message| message.message == MESSAGE),
            ),
            ("import request", case.import_waits() > 0),
        ];
        for (report, has_effect) in effects {
            assert_eq!(has_effect, applied, "{report} of {worker}");
        }
    }
    case.finish().await;
}

#[tokio::test]
async fn an_evaluation_abort_reaches_its_eval_job_on_a_worker_of_another_instance() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1)).await;
    let second = case.second_instance().await;
    second.connect(W2, w_all()).await;
    let key = eval_key(e1);
    second.assign_queued_evals().await;
    second
        .request_job(W2, JobKind::Flake)
        .await
        .expect("W2 gets eval:E1");
    drain_signals(&second, &[W2]);

    case.abort_evaluation(e1).await;
    case.settled().await;
    let requested = case.open_assignment(&key).await.expect("open(eval:E1)");
    assert!(requested.abort_requested_at.is_some());

    second
        .scheduler
        .apply_worker_commands()
        .await
        .expect("the holding instance applies the abort");
    let signals = second.signals(W2);
    assert!(
        signals
            .iter()
            .any(|s| matches!(s, SessionSignal::Abort { job_id, .. } if *job_id == key)),
        "{signals:?}"
    );

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn a_reattached_worker_keeps_the_job_limits_it_sent_before_the_core_respawn() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    case.limit_above_used_returns_none(W1, JobKind::Build).await;

    case.respawn_core().await;
    case.reattach(W1, &[]).await;
    case.admit_startable_moves().await;
    case.resync_startable_set().await;
    case.wait_for_scheduler().await;
    let claimed = case.claim_waiting_assignments(W1).await;

    assert_eq!(
        claimed.iter().map(|a| a.job_id()).collect::<Vec<_>>(),
        vec![case.key(A).await]
    );
    case.finish().await;
}

#[tokio::test]
async fn the_late_end_of_an_evicted_session_keeps_the_new_connection_of_its_worker() {
    let case = SchedulerCase::start(shape()).await;
    case.connect_reclaiming(W1, w_all()).await;
    let evicted = case.scheduler.current_worker_connection_id(W1);
    assert!(evicted.is_some());
    case.disconnect(W1).await;
    case.connect_reclaiming(W1, w_all()).await;
    let current = case.scheduler.current_worker_connection_id(W1);

    case.scheduler
        .unregister_worker_if_current(W1, evicted)
        .await;
    assert!(case.scheduler.is_worker_connected(W1).await);
    assert_eq!(case.scheduler.current_worker_connection_id(W1), current);

    case.scheduler
        .unregister_worker_if_current(W1, current)
        .await;
    assert!(!case.scheduler.is_worker_connected(W1).await);
    case.finish().await;
}

async fn claimed_but_not_sent(case: &SchedulerCase) -> (String, Vec<Assignment>) {
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;
    case.admit_startable_moves().await;
    let claimed = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("W1 gets build:A");
    let kept = case.scheduler.keep_still_assigned(W1, vec![claimed]).await;
    assert_eq!(kept.len(), 1);
    (a, kept)
}

#[tokio::test]
async fn a_job_taken_from_the_worker_during_its_claim_is_requeued_instead_of_sent() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;
    case.admit_startable_moves().await;
    case.scheduler.update_job_limit(W1, JobKind::Build, 1).await;
    case.wait_for_scheduler().await;
    let picked = case.drain_picked_assignments(W1);
    case.replace_authorization(W1, ProjectAccess::no_project_access(), w_all().caps)
        .await;
    let claimed = case.claim_picked_assignments(W1, picked).await;
    assert_eq!(claimed.len(), 1, "the claim does not check the access");

    let kept = case.scheduler.keep_still_assigned(W1, claimed).await;

    assert!(kept.is_empty());

    assert!(case.open_assignment(&a).await.is_none());
    assert_eq!(case.sb(A).await.status, BuildStatus::Queued);
    drain_signals(&case, &[W1]);
    case.finish().await;
}

#[tokio::test]
async fn a_job_aborted_after_its_claim_is_closed_instead_of_sent() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT)).await;
    let (a, claimed) = claimed_but_not_sent(&case).await;
    case.abort_evaluation(e1).await;

    let kept = case.scheduler.keep_still_assigned(W1, claimed).await;

    assert!(kept.is_empty());

    case.scheduler.write_queued_job_timelines().await;
    assert!(case.open_assignment(&a).await.is_none());
    assert_eq!(case.active(&a).await, None);
    assert_eq!(case.sb(A).await.status, BuildStatus::Aborted);
    drain_signals(&case, &[W1]);
    case.finish().await;
}

#[tokio::test]
async fn fleet_views_count_the_workers_and_running_jobs_of_both_instances() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let second = case.second_instance().await;
    second.connect(W2, w_all()).await;
    case.admit_startable_moves().await;
    second.resync_startable_set().await;
    second
        .request_job(W2, JobKind::Build)
        .await
        .expect("W2 gets build:A");
    case.connect(W1, w_all()).await;

    let fleet_ids = |workers: Vec<gradient_pool::WorkerInfo>| {
        let mut ids: Vec<String> = workers.into_iter().map(|w| w.id).collect();
        ids.sort();
        ids
    };
    assert_eq!(
        fleet_ids(case.scheduler.all_connected_workers().await.expect("fleet")),
        vec![W1.to_owned()],
        "the second instance has not written its worker state yet"
    );

    second
        .scheduler
        .publish_changed_worker_states()
        .await
        .expect("the second instance writes its worker state");
    assert_eq!(
        fleet_ids(case.scheduler.all_connected_workers().await.expect("fleet")),
        vec![W1.to_owned(), W2.to_owned()]
    );
    assert_eq!(
        fleet_ids(
            second
                .scheduler
                .all_connected_workers()
                .await
                .expect("fleet")
        ),
        vec![W2.to_owned()],
        "the first instance has not written its worker state yet"
    );
    let (_, jobs) = case
        .scheduler
        .all_instances_workers_and_active_jobs()
        .await
        .expect("fleet");
    assert!(
        matches!(jobs.as_slice(), [job] if job.worker_id == W2),
        "{jobs:?}"
    );
    let (workers, _, active) = case.scheduler.metrics_snapshot().await.expect("metrics");
    assert_eq!((workers, active), (2, 1));

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn jobs_taken_by_a_free_worker_are_never_reported() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_proxy_with_vm_kinds(PROXY, vec![x86_64_linux_vm_kind()])
        .await;
    case.connect_added_worker(W1, PROXY, w_all()).await;
    case.scheduler.update_job_limit(W1, JobKind::Build, 1).await;
    case.admit_startable_moves().await;

    let reports = case
        .wait_for_work_totals(PROXY, |totals| {
            matches!(totals.running.as_slice(), [(worker, running)] if worker == W1 && running.jobs == 1)
        })
        .await;

    assert!(
        reports.iter().all(|totals| totals.queued.is_empty()),
        "{reports:?}"
    );
    assert_eq!(case.claim_waiting_assignments(W1).await.len(), 1);
    drain_signals(&case, &[W1, PROXY]);
    case.finish().await;
}

#[tokio::test]
async fn the_report_is_sent_when_the_queue_becomes_empty() {
    let evaluation = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().one(evaluation, A, A_OUT)).await;
    case.connect_proxy_with_vm_kinds(PROXY, vec![x86_64_linux_vm_kind()])
        .await;
    case.admit_startable_moves().await;
    case.wait_for_work_totals(PROXY, |totals| {
        matches!(
            (totals.queued.as_slice(), totals.queued_by_job_size.as_slice()),
            ([(system, queued)], [size])
                if system == "x86_64-linux"
                    && queued.jobs == 1
                    && size.architecture == *system
                    && size.totals == *queued
        )
    })
    .await;

    case.abort_evaluation(evaluation).await;

    case.wait_for_work_totals(PROXY, |totals| {
        totals.queued.is_empty() && totals.queued_by_job_size.is_empty()
    })
    .await;
    drain_signals(&case, &[PROXY]);
    case.finish().await;
}

#[tokio::test]
async fn running_work_on_another_instance_is_reported() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let second = case.second_instance().await;
    case.connect_proxy_with_vm_kinds(PROXY, vec![x86_64_linux_vm_kind()])
        .await;
    second.connect_added_worker(W1, PROXY, w_all()).await;
    case.admit_startable_moves().await;
    case.wait_for_work_totals(PROXY, |totals| !totals.queued.is_empty())
        .await;
    second.resync_startable_set().await;
    second
        .request_job(W1, JobKind::Build)
        .await
        .expect("W1 gets build:A");

    second
        .scheduler
        .publish_changed_worker_states()
        .await
        .expect("the second instance writes its worker state");
    case.scheduler
        .sync_other_instance_workers()
        .await
        .expect("the first instance reads the state of W1");

    case.wait_for_work_totals(PROXY, |totals| {
        totals.queued.is_empty()
            && matches!(totals.running.as_slice(), [(worker, running)] if worker == W1 && running.jobs == 1)
    })
    .await;
    drain_signals(&second, &[W1]);
    drain_signals(&case, &[PROXY]);
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn work_of_another_instance_is_reported_when_the_own_worker_states_cannot_be_written() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let second = case.second_instance().await;
    case.connect_proxy_with_vm_kinds(PROXY, vec![x86_64_linux_vm_kind()])
        .await;
    second.connect_added_worker(W1, PROXY, w_all()).await;
    case.admit_startable_moves().await;
    second.resync_startable_set().await;
    second
        .request_job(W1, JobKind::Build)
        .await
        .expect("W1 gets build:A");
    second
        .scheduler
        .publish_changed_worker_states()
        .await
        .expect("the second instance writes its worker state");

    case.db
        .execute(
            "ALTER TABLE worker_connection ADD CONSTRAINT refuse_worker_states \
             CHECK (live_state IS NULL) NOT VALID",
        )
        .await;
    let pass = WorkerConnectionStateWrite {
        scheduler: case.scheduler.clone(),
    };
    assert!(pass.run().await.is_err(), "the write is refused");
    case.db
        .execute("ALTER TABLE worker_connection DROP CONSTRAINT refuse_worker_states")
        .await;

    case.wait_for_work_totals(PROXY, |totals| {
        matches!(totals.running.as_slice(), [(worker, running)] if worker == W1 && running.jobs == 1)
    })
    .await;
    drain_signals(&second, &[W1]);
    drain_signals(&case, &[PROXY]);
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn the_first_report_of_a_session_includes_the_other_instances() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT).one(e2, B, B_OUT)).await;
    let second = case.second_instance().await;
    second
        .connect_proxy_with_vm_kinds(OTHER_PROXY, vec![x86_64_linux_vm_kind()])
        .await;
    let projects = [case.db.project_of(e1).await, case.db.project_of(e2).await];
    second.authorize(OTHER_PROXY, &projects).await;
    second
        .connect_added_worker(W1, PROXY, w_all().slots(1))
        .await;
    case.admit_startable_moves().await;
    second.resync_startable_set().await;
    second
        .request_job(W1, JobKind::Build)
        .await
        .expect("W1 gets one of the builds");
    second
        .scheduler
        .publish_changed_worker_states()
        .await
        .expect("the second instance writes its worker states");

    case.connect_proxy_with_vm_kinds(PROXY, vec![x86_64_linux_vm_kind()])
        .await;
    let reports = case
        .wait_for_work_totals(PROXY, |totals| !totals.queued.is_empty())
        .await;

    for totals in &reports {
        assert!(
            matches!(totals.running.as_slice(), [(worker, running)] if worker == W1 && running.jobs == 1),
            "{reports:?}"
        );
        assert!(
            totals
                .queued
                .iter()
                .all(|(_, queued)| queued.millicores == 500),
            "both proxies share the waiting build: {reports:?}"
        );
    }
    drain_signals(&second, &[W1, OTHER_PROXY]);
    drain_signals(&case, &[PROXY]);
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn an_evaluation_finished_by_another_instance_is_no_longer_reported() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1)).await;
    let second = case.second_instance().await;
    case.connect_proxy_with_vm_kinds(PROXY, vec![x86_64_linux_vm_kind()])
        .await;
    case.assign_queued_evals().await;
    case.wait_for_work_totals(PROXY, |totals| {
        matches!(totals.queued.as_slice(), [(system, queued)] if system == "builtin" && queued.jobs == 1)
    })
    .await;

    let key = eval_key(e1);
    let assignment = second.evalrun(W1, e1).await;
    second
        .advance_evaluation(W1, &key, EvaluationStatus::EvaluatingDerivation)
        .await;
    second.report_eval_result(W1, &key, Vec::new()).await;
    second.complete(W1, &key, assignment, Vec::new(), 0).await;
    case.assign_queued_evals().await;

    assert!(!case.pending(&key).await);
    case.wait_for_work_totals(PROXY, |totals| totals.queued.is_empty())
        .await;
    drain_signals(&second, &[W1]);
    drain_signals(&case, &[PROXY]);
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn an_exec_job_taken_by_another_instance_leaves_the_queue() {
    let case = with_queued_job(EvaluationId::now_v7(), spec()).await;
    let second = case.second_instance().await;
    second.connect(W1, w_exec(inventory())).await;
    case.assign_exec_jobs().await;
    second.assign_exec_jobs().await;
    let taken = second
        .request_job(W1, JobKind::Exec)
        .await
        .expect("W1 gets the exec job");
    assert!(case.pending(taken.job_id()).await);

    case.assign_exec_jobs().await;

    assert!(!case.pending(taken.job_id()).await);
    drain_signals(&second, &[W1]);
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn a_proxy_gets_queued_work_from_a_running_evaluation_but_not_from_a_cached_build() {
    let (e1, cache) = (EvaluationId::now_v7(), CacheId::now_v7());
    let cached = with_attr(with_output(drv(B, &[]), B_OUT), &attr_of(B));
    let missing = with_attr(with_output(drv(A, &[]), A_OUT), &attr_of(A));
    let given = shape()
        .evalq(e1)
        .into_cache(cache)
        .cached_path(&computed_out_output_path_hash(&cached), "b");
    let case = SchedulerCase::start(given).await;
    case.connect_proxy_with_vm_kinds(PROXY, vec![x86_64_linux_vm_kind()])
        .await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let jobs = |totals: &ProxyWorkTotals| -> u32 {
        totals.queued.iter().map(|(_, totals)| totals.jobs).sum()
    };

    let mut pending = Vec::new();
    for reported in [cached, missing] {
        let path = test_derivation_store_file_name(&reported);
        case.report_eval_result(W1, &key, vec![reported]).await;
        case.probe_round(&[&path]).await;
        case.admit_startable_moves().await;
        pending.push(case.pending(&case.key(&path).await).await);
    }
    assert_eq!(pending, [false, true]);

    case.wait_for_work_totals(PROXY, |totals| jobs(totals) == 1)
        .await;
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::EvaluatingDerivation
    );
    drain_signals(&case, &[W1, PROXY]);
    case.finish().await;
}

#[tokio::test]
async fn a_drained_proxy_gets_no_queued_work_until_the_drain_is_removed() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_proxy_with_vm_kinds(PROXY, vec![x86_64_linux_vm_kind()])
        .await;
    case.admit_startable_moves().await;
    case.wait_for_work_totals(PROXY, |totals| !totals.queued.is_empty())
        .await;

    case.scheduler
        .mark_worker_draining_by_admin(PROXY)
        .await
        .expect("the drain is stored");
    case.wait_for_work_totals(PROXY, |totals| totals.queued.is_empty())
        .await;

    case.scheduler
        .cancel_worker_admin_drain(PROXY)
        .await
        .expect("the drain is removed");
    case.wait_for_work_totals(PROXY, |totals| !totals.queued.is_empty())
        .await;
    drain_signals(&case, &[PROXY]);
    case.finish().await;
}

#[tokio::test]
async fn a_draining_server_reports_running_but_no_queued_work_to_a_proxy() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT).one(
        EvaluationId::now_v7(),
        B,
        B_OUT,
    ))
    .await;
    case.connect_proxy_with_vm_kinds(PROXY, vec![x86_64_linux_vm_kind()])
        .await;
    case.connect_added_worker(W1, PROXY, w_all()).await;
    case.admit_startable_moves().await;
    case.request_job(W1, JobKind::Build)
        .await
        .expect("W1 gets a build");
    case.wait_for_work_totals(PROXY, |totals| {
        !totals.running.is_empty() && !totals.queued.is_empty()
    })
    .await;

    case.drain_server(true).await;
    case.wait_for_work_totals(PROXY, |totals| {
        !totals.running.is_empty() && totals.queued.is_empty()
    })
    .await;

    case.drain_server(false).await;
    case.wait_for_work_totals(PROXY, |totals| {
        !totals.running.is_empty() && !totals.queued.is_empty()
    })
    .await;
    drain_signals(&case, &[W1, PROXY]);
    case.finish().await;
}

#[tokio::test]
async fn a_stop_request_reaches_a_job_on_a_worker_of_another_instance() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let second = case.second_instance().await;
    second.connect(W2, w_all()).await;
    let a = case.key(A).await;
    case.admit_startable_moves().await;
    second.resync_startable_set().await;
    second
        .request_job(W2, JobKind::Build)
        .await
        .expect("W2 gets build:A");
    drain_signals(&second, &[W2]);
    let open = case.open_assignment(&a).await.expect("open(build:A)");

    case.scheduler
        .stop_job(open.id, a.clone())
        .await
        .expect("the stop is requested");
    let requested = case.open_assignment(&a).await.expect("still open");
    assert!(requested.abort_requested_at.is_some());
    assert!(second.signals(W2).is_empty());

    second
        .scheduler
        .apply_worker_commands()
        .await
        .expect("the holding instance applies the stop");
    let signals = second.signals(W2);
    assert!(
        matches!(signals.as_slice(), [SessionSignal::Abort { job_id, .. }] if *job_id == a),
        "{signals:?}"
    );
    let open = case
        .open_assignment(&a)
        .await
        .expect("open until the worker confirms the abort");
    assert_eq!(open.abort_requested_at, None);

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn a_stop_request_renewed_while_it_is_applied_stays_for_the_next_pass() {
    use gradient_db::cross_instance_worker_commands::{
        clear_abort_request_if_time_matches, list_open_abort_requests_for_local_dispatches,
    };

    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let second = case.second_instance().await;
    second.connect(W2, w_all()).await;
    let a = case.key(A).await;
    case.admit_startable_moves().await;
    second.resync_startable_set().await;
    second
        .request_job(W2, JobKind::Build)
        .await
        .expect("W2 gets build:A");
    let open = case.open_assignment(&a).await.expect("open(build:A)");

    case.scheduler
        .stop_job(open.id, a.clone())
        .await
        .expect("the stop is requested");
    let listed = list_open_abort_requests_for_local_dispatches(
        &second.ctx.worker_db,
        second.ctx.server_instance_id,
    )
    .await
    .expect("the requests are read");
    tokio::time::sleep(Duration::from_millis(5)).await;
    case.scheduler
        .stop_job(open.id, a.clone())
        .await
        .expect("the stop is requested again");
    for (dispatch, _, requested_at) in &listed {
        clear_abort_request_if_time_matches(&second.ctx.worker_db, *dispatch, *requested_at)
            .await
            .expect("the applied request is cleared");
    }
    let renewed = case.open_assignment(&a).await.expect("still open");

    assert_eq!(listed.len(), 1);
    assert!(renewed.abort_requested_at.is_some());

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn w43_a_worker_that_found_no_job_gets_a_later_build_without_asking_again_while_a_full_and_a_draining_worker_get_nothing()
 {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    for worker in [W1, W2, W3] {
        case.connect(worker, w_build()).await;
    }
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    let taken = case.request_job(W2, JobKind::Build).await;
    assert_eq!(
        taken.map(|j| j.job_id().to_owned()),
        Some(a),
        "after 1: W2 took build:A"
    );
    case.check("step 1").await;

    for worker in [W1, W2, W3] {
        case.idle(worker, JobKind::Build).await;
        case.job_limit(worker, JobKind::Build, 1).await;
    }
    case.draining(W3).await;
    case.check("step 2").await;

    case.seed(shape().one(EvaluationId::now_v7(), B, B_OUT))
        .await;
    case.admit_startable_moves().await;
    let b = case.key(B).await;
    assert_eq!(
        case.claim_waiting_assignments(W2).await.len(),
        0,
        "after 3: the full W2 gets nothing"
    );
    assert_eq!(
        case.claim_waiting_assignments(W3).await.len(),
        0,
        "after 3: the draining W3 gets nothing"
    );
    let answered: Vec<String> = case
        .claim_waiting_assignments(W1)
        .await
        .iter()
        .map(|j| j.job_id().to_owned())
        .collect();
    assert_eq!(
        answered,
        vec![b],
        "After 3: W1 received build:B with no additional request."
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn w44_a_worker_with_two_build_slots_and_a_job_limit_of_one_gets_one_build_and_raising_the_limit_hands_out_the_other()
 {
    let case = SchedulerCase::start(shape().two(EvaluationId::now_v7())).await;
    case.connect(W1, w_build().slots(2)).await;
    case.admit_startable_moves().await;
    case.check("step 1").await;

    let first = case.job_limit(W1, JobKind::Build, 1).await;
    assert_eq!(
        first.len(),
        1,
        "after 2: a job limit of one hands out one build"
    );
    case.check("step 2").await;

    let other = case.job_limit(W1, JobKind::Build, 2).await;
    assert_eq!(
        sorted(vec![
            first[0].job_id().to_owned(),
            other[0].job_id().to_owned()
        ]),
        sorted(vec![case.key(A).await, case.key(B).await]),
        "after 3: the raised limit hands out the other build"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn w_fill_a_disconnect_returns_unsent_picks_at_once() {
    let case = SchedulerCase::start(shape().two(EvaluationId::now_v7())).await;
    case.connect_reclaiming(W1, w_build().slots(2)).await;
    case.connect(W2, w_build().slots(2)).await;
    case.admit_startable_moves().await;
    case.scheduler.update_job_limit(W1, JobKind::Build, 2).await;
    case.wait_for_scheduler().await;
    assert_eq!(
        case.drain_picked_assignments(W1).len(),
        2,
        "after 1: W1 has two picks that were never sent"
    );
    case.check("step 1").await;

    case.disconnect(W1).await;
    let refilled = case.job_limit(W2, JobKind::Build, 2).await;
    assert_eq!(
        sorted(refilled.iter().map(|j| j.job_id().to_owned()).collect()),
        sorted(vec![case.key(A).await, case.key(B).await]),
        "after 2: the unsent picks go to W2 without waiting for the reclaim grace"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn w_fill_a_reclaimed_worker_with_three_jobs_and_limit_four_gets_one_more_job() {
    let case = SchedulerCase::start(
        shape()
            .two(EvaluationId::now_v7())
            .startable(C, C_OUT)
            .startable(D, D_OUT)
            .startable(N, N_OUT),
    )
    .await;
    case.connect_reclaiming(W1, w_build().slots(4)).await;
    case.admit_startable_moves().await;
    let running: Vec<(String, DispatchedJobId)> = case
        .job_limit(W1, JobKind::Build, 3)
        .await
        .iter()
        .map(|j| (j.job_id().to_owned(), j.assignment_id()))
        .collect();
    assert_eq!(running.len(), 3, "after 1: W1 runs three builds");
    case.disconnect(W1).await;
    case.check("step 1").await;

    case.connect_reclaiming(W1, w_build().slots(4)).await;
    let ids: Vec<DispatchedJobId> = running.iter().map(|(_, id)| *id).collect();
    let reclaimed = case.reclaim(W1, &ids).await;
    assert_eq!(
        sorted(
            reattached_keys(&reclaimed)
                .into_iter()
                .map(|(key, _)| key)
                .collect()
        ),
        sorted(running.iter().map(|(key, _)| key.clone()).collect()),
        "after 2: W1 reclaims its three builds"
    );
    case.check("step 2").await;

    let more = case.job_limit(W1, JobKind::Build, 4).await;
    assert_eq!(more.len(), 1, "after 3: a limit of four adds one build");
    for (key, id) in &running {
        assert_eq!(
            case.open_assignment(key).await.map(|row| row.id),
            Some(*id),
            "after 3: {key} keeps its assignment"
        );
        assert_eq!(case.active(key).await.as_deref(), Some(W1));
    }
    let mut pending = Vec::new();
    for path in [A, B, C, D, N] {
        let key = case.key(path).await;
        if case.pending(&key).await {
            pending.push(key);
        }
    }
    assert_eq!(pending.len(), 1, "after 3: one build stays pending");
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn w_fill_a_veto_that_lifts_without_an_event_is_filled_by_the_tick() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_build()).await;
    case.connect(W2, w_build()).await;
    let a = case.key(A).await;
    case.admit_startable_moves().await;
    let first = case.job_limit(W1, JobKind::Build, 1).await;
    assert_eq!(
        first.iter().map(|j| j.job_id()).collect::<Vec<_>>(),
        vec![a.as_str()],
        "after 1: W1 gets build:A"
    );
    case.check("step 1").await;

    case.reject(W1, &a).await;
    case.wait_for_scheduler().await;
    assert!(
        case.claim_waiting_assignments(W1).await.is_empty(),
        "after 2: the rejection hold keeps build:A from W1"
    );
    assert!(case.pending(&a).await, "after 2: pending(build:A)");
    case.check("step 2").await;

    case.expire_rejection_holds().await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let refilled = case.claim_waiting_assignments(W1).await;
    assert_eq!(
        refilled.iter().map(|j| j.job_id()).collect::<Vec<_>>(),
        vec![a.as_str()],
        "after 3: the fill tick hands build:A to W1 without another message"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn w_fill_lowering_the_limit_with_assignments_in_flight_requeues_without_hold() {
    let case = SchedulerCase::start(shape().two(EvaluationId::now_v7())).await;
    case.connect(W1, w_build().slots(2)).await;
    case.connect(W2, w_build()).await;
    case.admit_startable_moves().await;
    case.scheduler.update_job_limit(W1, JobKind::Build, 2).await;
    case.wait_for_scheduler().await;
    let picked = case.drain_picked_assignments(W1);
    assert_eq!(picked.len(), 2, "after 1: W1 has two picks in flight");

    case.scheduler.update_job_limit(W1, JobKind::Build, 1).await;
    let claimed = case.claim_picked_assignments(W1, picked).await;
    assert_eq!(claimed.len(), 2, "after 2: both picks are sent");
    let over = claimed[1].job_id().to_owned();
    case.reject_over_limit(W1, &over).await;
    case.wait_for_scheduler().await;
    assert!(
        case.pending(&over).await,
        "after 2: the rejected build is pending"
    );
    assert!(
        case.claim_waiting_assignments(W1).await.is_empty(),
        "after 2: W1 runs one build against a limit of one, so the build does not come back"
    );
    case.check("step 2").await;

    let again = case.job_limit(W1, JobKind::Build, 2).await;
    assert_eq!(
        again.iter().map(|j| j.job_id()).collect::<Vec<_>>(),
        vec![over.as_str()],
        "after 3: raising the limit hands the build back to W1"
    );
    case.check("step 3").await;

    case.finish().await;
}

fn drain_signals(case: &SchedulerCase, workers: &[&str]) {
    for worker in workers {
        case.signals(worker);
    }
}

fn sorted(mut keys: Vec<String>) -> Vec<String> {
    keys.sort();
    keys
}

fn closes(rows: &[dispatched_job::Model]) -> Vec<(DispatchedJobId, Option<DispatchedJobOutcome>)> {
    rows.iter().map(|row| (row.id, row.outcome)).collect()
}

fn verdicts(
    attempts: &[build_attempt::Model],
) -> Vec<(AttemptOutcome, Option<AttemptFailureReason>)> {
    attempts.iter().map(|t| (t.outcome, t.reason)).collect()
}

fn running(attempts: &[build_attempt::Model]) -> Vec<Option<DispatchedJobId>> {
    attempts
        .iter()
        .filter(|t| t.outcome == AttemptOutcome::Running)
        .map(|t| t.dispatched_job)
        .collect()
}

async fn state_of(
    case: &SchedulerCase,
    path: &str,
) -> (
    Vec<dispatched_job::Model>,
    Vec<build_attempt::Model>,
    derivation_build::Model,
) {
    (
        case.assignments(&case.key(path).await).await,
        case.attempts(path).await,
        case.sb(path).await,
    )
}

async fn waiting_of(
    case: &SchedulerCase,
    evaluation: EvaluationId,
) -> (EvaluationStatus, Option<serde_json::Value>) {
    let row = case.evaluation(evaluation).await;
    (row.status, row.waiting_reason)
}

async fn queue_job_with_nine_lost_attempts() -> SchedulerCase {
    let case = with_queued_job(EvaluationId::now_v7(), spec()).await;
    let lost = i16::from(AttemptEndReason::Lost);
    case.db
        .execute(&format!(
            "INSERT INTO exec_job_attempt \
             (id, exec_job, assignment_id, worker, number, started_at, ended_at, end_reason) \
             SELECT gen_random_uuid(), j.id, gen_random_uuid(), '{W9}', n, \
             j.created_at, j.created_at, {lost} \
             FROM exec_job j, generate_series(1, 9) n"
        ))
        .await;
    case
}

async fn request_exec_job_expect_some(case: &SchedulerCase, worker: &str) {
    case.assign_exec_jobs().await;
    assert!(
        case.request_job(worker, JobKind::Exec).await.is_some(),
        "{worker} gets the exec job"
    );
}

async fn read_job_status_and_last_attempt(
    case: &SchedulerCase,
) -> (ExecJobStatus, i32, Option<String>) {
    let status = case.db.rows::<exec_job::Entity>().await[0].status;
    let last = case
        .db
        .rows::<exec_job_attempt::Entity>()
        .await
        .into_iter()
        .max_by_key(|attempt| attempt.number)
        .expect("the exec job has an attempt");
    (status, last.number, last.message)
}

fn lost_workers(seed: Shape, losses: usize) -> Shape {
    (0..losses).fold(seed, |seed, _| {
        seed.attempt(
            AttemptOutcome::Aborted,
            Some(AttemptFailureReason::WorkerLost),
        )
    })
}

fn closed_eval_rows(seed: Shape, abandoned: usize) -> Shape {
    [
        (DispatchedJobOutcome::Completed, 3),
        (DispatchedJobOutcome::Failed, 2),
        (DispatchedJobOutcome::Abandoned, abandoned),
    ]
    .into_iter()
    .flat_map(|(outcome, rows)| std::iter::repeat_n(outcome, rows))
    .fold(seed, |seed, outcome| {
        seed.eval_assignment().closed(outcome, ago(3600))
    })
}
