/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::exec_jobs::run_again::RunRefusal;
use gradient_entity::build::BuildStatus;
use gradient_entity::dispatched_job::{self, DispatchedJobKind, DispatchedJobOutcome};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::exec_job::{self, ExecJobStatus};
use gradient_entity::exec_job_attempt;
use gradient_entity::exec_job_attempt::AttemptEndReason;
use gradient_entity::exec_job_continuation::{self, ContinuationStatus};
use gradient_entity::exec_job_metric;
use gradient_entity::ids::{DispatchedJobId, EvaluationId, ProjectId};
use gradient_fixtures::shape::{Shape, shape};
use gradient_pool::session_port::SessionSignal;
use gradient_types::WaitingReason;
use gradient_types::exec::{DISABLED_FOR_TASK, ExecInventory, ExecSpec, Phase, SopsFile};
use gradient_wire::types::{BuildFailureKind, ExecMetrics};
use gradient_wire::types::{DiscoveredDerivation, FlakeSource, Job, JobKind};
use gradient_wire::worker_store_path_bloom_filter::decode_store_path_hash_into_two_u64_words;

use super::{
    A, A_DEV, A_OUT, B, B_OUT, CaseShapes, SchedulerCase, drv, drv_path, eval_key, failure,
    test_derivation_store_file_name, w_all, w_exec, with_attr, with_output, x86_64_linux_vm_kind,
};
use crate::jobs::{Assignment, exec_job_key};
use crate::test_jobs::allow_all;

pub(super) const W1: &str = "w1";
pub(super) const W2: &str = "w2";
pub(super) const ATTR: &str = "apps.x86_64-linux.a";

pub(super) fn exec_shape(evaluation: EvaluationId) -> Shape {
    shape()
        .evaluation(evaluation)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(A)
        .inputs_recorded()
        .probed()
        .drv_cached()
        .entry_point(ATTR)
        .job()
        .output(A_OUT)
        .build_status(BuildStatus::Completed)
        .cached_output(A)
}

pub(super) fn spec() -> ExecSpec {
    ExecSpec {
        program: format!("/nix/store/{A_OUT}-a/bin/a"),
        nodes: 1,
        ..ExecSpec::default()
    }
}

pub(super) fn inventory() -> ExecInventory {
    ExecInventory {
        labels: vec![W1.into()],
        allow: allow_all(),
        ..ExecInventory::default()
    }
}

async fn seed_queued_job(case: &SchedulerCase, spec: &ExecSpec) {
    let retries = spec.retries;
    let spec = serde_json::to_string(spec).expect("the spec encodes");
    case.db.execute("UPDATE task SET exec_enabled = true").await;
    case.db
        .execute(&format!(
            "UPDATE entry_point SET exec = '{spec}'::jsonb WHERE eval = '{ATTR}'"
        ))
        .await;
    case.db
        .execute(&format!(
            "INSERT INTO exec_job (id, evaluation, entry_point, program_derivation, requirement, \
             spec, retries_left, status, created_at) \
             SELECT gen_random_uuid(), e.evaluation, e.id, e.derivation, jsonb_build_object('architecture', 'x86_64-linux'), e.exec, \
             {retries}, 0, now() AT TIME ZONE 'UTC' FROM entry_point e WHERE e.exec IS NOT NULL"
        ))
        .await;
}

pub(super) async fn with_queued_job(evaluation: EvaluationId, spec: ExecSpec) -> SchedulerCase {
    SchedulerCase::start_then(exec_shape(evaluation), async |case| {
        seed_queued_job(case, &spec).await;
    })
    .await
}

async fn dispatched(case: &SchedulerCase) -> (String, DispatchedJobId) {
    case.connect(W1, w_exec(inventory())).await;
    case.assign_exec_jobs().await;
    let assignment = case
        .request_job(W1, JobKind::Exec)
        .await
        .expect("an exec job");
    (assignment.job_id().to_owned(), assignment.assignment_id())
}

async fn the_attempt(case: &SchedulerCase) -> exec_job_attempt::Model {
    let mut attempts = case.db.rows::<exec_job_attempt::Entity>().await;
    assert_eq!(attempts.len(), 1, "one attempt");
    attempts.remove(0)
}

async fn the_job(case: &SchedulerCase) -> exec_job::Model {
    let mut jobs = case.db.rows::<exec_job::Entity>().await;
    assert_eq!(jobs.len(), 1, "one exec job");
    jobs.remove(0)
}

#[tokio::test]
async fn a_queued_exec_job_reaches_a_matching_exec_worker() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_job(e1, spec()).await;
    case.connect(W1, w_exec(inventory())).await;

    case.assign_exec_jobs().await;
    let assignment = case
        .request_job(W1, JobKind::Exec)
        .await
        .expect("after 1: an exec job");

    assert!(
        matches!(assignment.job, Job::Exec(_)),
        "after 1: the job kind"
    );
    let job = the_job(&case).await;
    assert_eq!(job.status, ExecJobStatus::Starting, "after 1: the job");
    let attempts = case.db.rows::<exec_job_attempt::Entity>().await;
    assert_eq!(
        attempts
            .iter()
            .map(|a| (a.number, a.worker.as_str()))
            .collect::<Vec<_>>(),
        vec![(1, W1)],
        "after 1: the attempts"
    );
    let rows = case.db.rows::<dispatched_job::Entity>().await;
    assert_eq!(
        rows.iter().map(|r| r.kind).collect::<Vec<_>>(),
        vec![DispatchedJobKind::Exec],
        "after 1: the dispatched rows"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_queued_exec_job_counts_the_exec_workers_of_other_instances() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_job(e1, spec()).await;
    let second = case.second_instance().await;
    second
        .connect_for_projects(W2, w_exec(inventory()), &[case.db.project_of(e1).await])
        .await;
    second
        .scheduler
        .publish_changed_worker_states()
        .await
        .expect("the second instance writes its worker state");

    case.assign_exec_jobs().await;

    assert_eq!(the_job(&case).await.waiting_reason, None);
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn queued_exec_job_program_closure_inputs_probe_words_sizes_flake_source_zero_no_probe_words()
{
    let e1 = EvaluationId::now_v7();
    let shape = exec_shape(e1)
        .derivation(B)
        .inputs_recorded()
        .job()
        .probed()
        .drv_cached()
        .output(B_OUT)
        .build_status(BuildStatus::Completed)
        .cached_output(B)
        .derivation(A)
        .runtime_depends_on(B);
    let case = SchedulerCase::start_then(shape, async |case| {
        seed_queued_job(case, &spec()).await;
    })
    .await;
    case.connect(W1, w_exec(inventory())).await;

    case.assign_exec_jobs().await;
    let rows = case.db.rows::<exec_job::Entity>().await;
    let key = exec_job_key(rows[0].id);
    let job = case
        .pending_job(&key)
        .await
        .expect("after 1: the exec job is pending");

    let mut inputs: Vec<(Option<[u64; 2]>, u64)> = job
        .direct_inputs()
        .iter()
        .map(|input| (input.store_path_bloom_filter_probe_words, input.nar_size))
        .collect();
    inputs.sort();
    let mut expected = vec![
        (decode_store_path_hash_into_two_u64_words(A_OUT), 5),
        (None, 0),
        (decode_store_path_hash_into_two_u64_words(B_OUT), 5),
    ];
    expected.sort();
    assert_eq!(
        inputs, expected,
        "after 1: the program and its runtime dependency with their sizes, plus the uploaded source without a size"
    );
    case.finish().await;
}

#[tokio::test]
async fn an_unplaceable_job_stores_its_wait_reason() {
    let e1 = EvaluationId::now_v7();
    let printer = ExecSpec {
        labels: vec!["3d-printer".into()],
        ..spec()
    };
    let case = with_queued_job(e1, printer).await;
    case.connect(W1, w_exec(inventory())).await;

    case.assign_exec_jobs().await;

    let reason = the_job(&case)
        .await
        .waiting_reason
        .as_ref()
        .and_then(WaitingReason::from_json);
    assert!(
        matches!(
            reason,
            Some(WaitingReason::ExecWorkers {
                matching_workers: 0,
                ..
            })
        ),
        "after 1: the wait reason: {reason:?}"
    );
    case.finish().await;
}

fn no_ssh_inventory() -> ExecInventory {
    let mut inventory = inventory();
    inventory.allow.ssh = false;
    inventory
}

fn ssh_spec() -> ExecSpec {
    ExecSpec {
        ssh: Some(true),
        ..spec()
    }
}

#[tokio::test]
async fn a_job_no_worker_can_run_fails_after_the_grace() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_job(e1, ssh_spec()).await;
    case.connect(W1, w_exec(no_ssh_inventory())).await;

    case.assign_exec_jobs().await;
    assert_eq!(
        the_job(&case).await.status,
        ExecJobStatus::Queued,
        "after 1: waits out the grace"
    );

    case.backdate_unplaceable_exec_jobs(301);
    case.assign_exec_jobs().await;
    let job = the_job(&case).await;
    assert_eq!(
        (job.status, job.waiting_reason, job.message.as_deref()),
        (
            ExecJobStatus::Failed,
            None,
            Some(
                "No connected worker offers ssh. Enable waiting for workers on the task to wait instead."
            )
        ),
        "after 2: the job"
    );
    case.finish().await;
}

#[tokio::test]
async fn an_exec_job_waits_past_the_grace_for_a_vm_kind_that_can_run_it() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_job(e1, ssh_spec()).await;
    case.connect(W1, w_exec(no_ssh_inventory())).await;
    let mut vm_kind = x86_64_linux_vm_kind();
    vm_kind.capabilities.exec = true;
    vm_kind.exec = Some(inventory());
    case.connect_proxy_with_vm_kinds("proxy", vec![vm_kind])
        .await;

    case.assign_exec_jobs().await;
    case.backdate_unplaceable_exec_jobs(301);
    case.assign_exec_jobs().await;

    let job = the_job(&case).await;
    assert_eq!(
        (job.status, job.waiting_reason),
        (ExecJobStatus::Queued, None)
    );
    case.finish().await;
}

#[tokio::test]
async fn a_task_waiting_for_workers_keeps_a_job_no_worker_can_run() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start_then(exec_shape(e1), async |case| {
        seed_queued_job(case, &ssh_spec()).await;
        case.db
            .execute("UPDATE task SET wait_for_workers = true")
            .await;
    })
    .await;
    case.connect(W1, w_exec(no_ssh_inventory())).await;

    case.assign_exec_jobs().await;
    case.backdate_unplaceable_exec_jobs(301);
    case.assign_exec_jobs().await;

    let job = the_job(&case).await;
    let reason = job
        .waiting_reason
        .as_ref()
        .and_then(WaitingReason::from_json);
    assert_eq!(job.status, ExecJobStatus::Queued, "after 1: the job");
    assert!(
        matches!(&reason, Some(WaitingReason::ExecWorkers { unmet, .. }) if unmet.ssh),
        "after 1: the wait reason names ssh: {reason:?}"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_job_waiting_for_a_busy_worker_is_kept_past_the_grace() {
    let e1 = EvaluationId::now_v7();
    let two_cpus = ExecSpec {
        guest: gradient_types::exec::GuestSize::default_request(),
        ..spec()
    };
    let case = with_queued_job(e1, two_cpus).await;
    let busy = ExecInventory {
        guest_capacity: gradient_types::exec::GuestCapacity {
            cpus: gradient_types::exec::ResourceAmount { total: 4, free: 0 },
            memory_mb: gradient_types::exec::ResourceAmount {
                total: 64_000,
                free: 64_000,
            },
            disk_mb: gradient_types::exec::ResourceAmount {
                total: 100_000,
                free: 100_000,
            },
        },
        ..inventory()
    };
    case.connect(W1, w_exec(busy)).await;

    case.assign_exec_jobs().await;
    case.backdate_unplaceable_exec_jobs(301);
    case.assign_exec_jobs().await;

    let job = the_job(&case).await;
    let reason = job
        .waiting_reason
        .as_ref()
        .and_then(WaitingReason::from_json);
    assert_eq!(job.status, ExecJobStatus::Queued, "after 1: the job");
    assert!(
        matches!(
            reason,
            Some(WaitingReason::ExecWorkers {
                matching_workers: 1,
                ..
            })
        ),
        "after 1: the worker fits once it is free: {reason:?}"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_lost_worker_requeues_its_exec_job_without_a_retry() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_job(
        e1,
        ExecSpec {
            retries: 2,
            ..spec()
        },
    )
    .await;
    dispatched(&case).await;

    case.disconnect(W1).await;

    let job = the_job(&case).await;
    assert_eq!(
        (job.status, job.retries_left),
        (ExecJobStatus::Queued, 2),
        "after 1: re-queued with its retries"
    );
    assert_eq!(
        the_attempt(&case).await.end_reason,
        Some(AttemptEndReason::Lost),
        "after 1: the attempt"
    );
    case.finish().await;
}

#[tokio::test]
async fn an_exec_job_whose_row_closed_without_a_requeue_is_requeued_after_the_grace() {
    let case = with_queued_job(EvaluationId::now_v7(), spec()).await;
    let (_, assignment) = dispatched(&case).await;
    gradient_db::scheduling::assignment_record::abandon_open_assignments(
        &case.ctx.worker_db,
        &[assignment],
    )
    .await
    .expect("the row closes without a requeue");
    case.respawn_core().await;

    case.run_orphaned_dispatch_pass().await;
    assert_eq!(
        the_attempt(&case).await.end_reason,
        None,
        "after 1: the attempt stays open inside the grace"
    );

    case.db
        .execute(&format!(
            "UPDATE dispatched_job SET finished_at = finished_at - interval '901 seconds' \
             WHERE id = '{assignment}'"
        ))
        .await;
    case.run_orphaned_dispatch_pass().await;
    assert_eq!(
        the_attempt(&case).await.end_reason,
        Some(AttemptEndReason::Lost),
        "after 2: the attempt"
    );
    assert_eq!(
        the_job(&case).await.status,
        ExecJobStatus::Queued,
        "after 2: the job"
    );
    case.finish().await;
}

#[tokio::test]
async fn an_exec_job_with_an_unsaved_end_report_ends_after_the_grace() {
    for (outcome, expected) in [
        (DispatchedJobOutcome::Completed, ExecJobStatus::Completed),
        (DispatchedJobOutcome::Failed, ExecJobStatus::Failed),
    ] {
        let case = with_queued_job(EvaluationId::now_v7(), spec()).await;
        let (_, assignment) = dispatched(&case).await;
        case.db
            .execute(&format!(
                "UPDATE dispatched_job SET outcome = {}, \
                 finished_at = (now() AT TIME ZONE 'UTC') - interval '901 seconds' \
                 WHERE id = '{assignment}'",
                i16::from(outcome)
            ))
            .await;
        case.respawn_core().await;

        case.run_orphaned_dispatch_pass().await;

        assert_eq!(the_job(&case).await.status, expected, "{outcome:?}");
        case.finish().await;
    }
}

#[tokio::test]
async fn a_non_zero_exit_reported_by_the_worker_restarts_the_job() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_job(
        e1,
        ExecSpec {
            retries: 1,
            ..spec()
        },
    )
    .await;
    let (key, assignment) = dispatched(&case).await;

    case.fail(W1, &key, assignment, failure(BuildFailureKind::Permanent))
        .await;

    let job = the_job(&case).await;
    assert_eq!(
        (job.status, job.retries_left),
        (ExecJobStatus::Queued, 0),
        "after 1: re-queued with the retry spent"
    );
    assert_eq!(
        the_attempt(&case).await.end_reason,
        Some(AttemptEndReason::Failed),
        "after 1: the attempt"
    );
    case.finish().await;
}

#[tokio::test]
async fn an_abort_sends_abort_job_and_ends_aborted() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_job(e1, spec()).await;
    let (key, _) = dispatched(&case).await;
    case.signals(W1);

    let aborted = case
        .scheduler
        .abort_exec_job(the_job(&case).await.id, false)
        .await
        .expect("the abort runs");

    assert!(aborted, "after 1: the job was open");
    assert_eq!(
        the_job(&case).await.status,
        ExecJobStatus::Aborted,
        "after 1: the job"
    );
    assert!(
        case.signals(W1)
            .iter()
            .any(|s| matches!(s, SessionSignal::Abort { job_id, .. } if *job_id == key)),
        "after 1: the worker was told to abort {key}"
    );
    case.finish().await;
}

fn stops_at_phase_end(signals: &[SessionSignal], key: &str) -> bool {
    signals
        .iter()
        .any(|s| matches!(s, SessionSignal::StopJobAtPhaseEnd { job_id } if job_id == key))
}

fn aborts(signals: &[SessionSignal], key: &str) -> bool {
    signals
        .iter()
        .any(|s| matches!(s, SessionSignal::Abort { job_id, .. } if job_id == key))
}

async fn dispatched_in_a_finishing_phase(e1: EvaluationId) -> (SchedulerCase, String) {
    let case = with_queued_job(e1, spec()).await;
    let (key, _) = dispatched(&case).await;
    case.scheduler.handle_exec_started(W1, &key).await;
    case.scheduler
        .handle_exec_phase(W1, &key, "migrate".into(), Vec::new(), true)
        .await;
    case.signals(W1);
    (case, key)
}

#[tokio::test]
async fn an_abort_in_a_finishing_phase_stops_the_job_at_the_phase_end() {
    let e1 = EvaluationId::now_v7();
    let (case, key) = dispatched_in_a_finishing_phase(e1).await;
    let id = the_job(&case).await.id;

    let accepted = case
        .scheduler
        .abort_exec_job(id, false)
        .await
        .expect("the abort runs");

    assert!(accepted, "after 1: the open job takes the abort");
    let job = the_job(&case).await;
    assert!(
        !job.status.is_terminal() && job.abort_requested_at.is_some(),
        "after 1: the job waits for its phase: {job:?}"
    );
    let signals = case.signals(W1);
    assert!(
        stops_at_phase_end(&signals, &key) && !aborts(&signals, &key),
        "after 1: the worker stops {key} at the phase end: {signals:?}"
    );

    case.scheduler.handle_exec_started(W1, &key).await;
    assert!(
        stops_at_phase_end(&case.signals(W1), &key),
        "after 2: a started program hears the stop again"
    );

    case.scheduler
        .abort_exec_job(id, true)
        .await
        .expect("the force abort runs");

    assert_eq!(
        the_job(&case).await.status,
        ExecJobStatus::Aborted,
        "after 3: the job"
    );
    assert!(
        aborts(&case.signals(W1), &key),
        "after 3: the worker was told to abort {key}"
    );
    case.finish().await;
}

#[tokio::test]
async fn an_abort_whose_caller_leaves_still_reaches_the_worker() {
    let case = with_queued_job(EvaluationId::now_v7(), spec()).await;
    let (key, _) = dispatched(&case).await;
    let id = the_job(&case).await.id;
    let abort = case.scheduler.abort_exec_job(id, true);
    let left = tokio::time::timeout(std::time::Duration::ZERO, abort).await;
    assert!(left.is_err(), "the caller leaves before the abort ends");
    case.settled().await;

    assert_eq!(the_job(&case).await.status, ExecJobStatus::Aborted);
    assert!(aborts(&case.signals(W1), &key));
    case.finish().await;
}

#[tokio::test]
async fn reattached_worker_still_gets_abort_at_phase_end() {
    let case = with_queued_job(EvaluationId::now_v7(), spec()).await;
    case.connect_reclaiming(W1, w_exec(inventory())).await;
    case.assign_exec_jobs().await;
    let assignment = case
        .request_job(W1, JobKind::Exec)
        .await
        .expect("an exec job");
    let key = assignment.job_id().to_owned();
    case.scheduler.handle_exec_started(W1, &key).await;
    case.scheduler
        .handle_exec_phase(W1, &key, "migrate".into(), Vec::new(), true)
        .await;
    case.scheduler
        .abort_exec_job(the_job(&case).await.id, false)
        .await
        .expect("the abort runs");

    case.disconnect(W1).await;
    case.connect_reclaiming(W1, w_exec(inventory())).await;
    case.signals(W1);
    case.reclaim(W1, &[assignment.assignment_id()]).await;

    let signals = case.signals(W1);
    assert!(
        stops_at_phase_end(&signals, &key) && !aborts(&signals, &key),
        "the reattached worker stops {key} at the phase end: {signals:?}"
    );
    case.finish().await;
}

#[tokio::test]
async fn an_abort_on_another_instance_stops_the_job_at_the_phase_end() {
    let case = with_queued_job(EvaluationId::now_v7(), spec()).await;
    let second = case.second_instance().await;
    second.connect(W2, w_exec(inventory())).await;
    second.assign_exec_jobs().await;
    let key = second
        .request_job(W2, JobKind::Exec)
        .await
        .expect("W2 gets the exec job")
        .job_id()
        .to_owned();
    second.scheduler.handle_exec_started(W2, &key).await;
    second
        .scheduler
        .handle_exec_phase(W2, &key, "migrate".into(), Vec::new(), true)
        .await;
    second.signals(W2);

    case.scheduler
        .abort_exec_job(the_job(&case).await.id, false)
        .await
        .expect("the abort runs");
    second
        .scheduler
        .apply_worker_commands()
        .await
        .expect("the requests are applied");

    let signals = second.signals(W2);
    assert!(
        stops_at_phase_end(&signals, &key) && !aborts(&signals, &key),
        "the instance of W2 stops {key} at the phase end: {signals:?}"
    );
    let dispatch = case.db.rows::<dispatched_job::Entity>().await;
    assert!(
        dispatch
            .iter()
            .all(|row| row.stop_after_phase_requested_at.is_none()),
        "the applied request is cleared: {dispatch:?}"
    );

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn an_evaluation_abort_lets_a_finishing_phase_end_until_a_force_abort() {
    let e1 = EvaluationId::now_v7();
    let (case, key) = dispatched_in_a_finishing_phase(e1).await;

    case.abort_evaluation(e1).await;

    let signals = case.signals(W1);
    assert!(
        stops_at_phase_end(&signals, &key) && !aborts(&signals, &key),
        "after 1: the worker stops {key} at the phase end: {signals:?}"
    );

    case.scheduler.force_abort_evaluation_exec_jobs(e1).await;

    assert_eq!(
        the_job(&case).await.status,
        ExecJobStatus::Aborted,
        "after 2: the job"
    );
    assert!(
        aborts(&case.signals(W1), &key),
        "after 2: the worker was told to abort {key}"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_guest_shutdown_aborts_the_job_without_a_retry() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_job(
        e1,
        ExecSpec {
            retries: 2,
            ..spec()
        },
    )
    .await;
    let (key, _) = dispatched(&case).await;
    case.signals(W1);

    case.scheduler.handle_exec_abort_requested(W2, &key).await;
    assert_eq!(
        the_job(&case).await.status,
        ExecJobStatus::Starting,
        "after 1: a request of another worker changes nothing"
    );

    case.scheduler.handle_exec_abort_requested(W1, &key).await;

    let job = the_job(&case).await;
    assert_eq!(
        (job.status, job.retries_left),
        (ExecJobStatus::Aborted, 2),
        "after 2: aborted with its retries left"
    );
    assert_eq!(
        the_attempt(&case).await.end_reason,
        Some(AttemptEndReason::Aborted),
        "after 2: the attempt"
    );
    assert!(
        case.signals(W1)
            .iter()
            .any(|s| matches!(s, SessionSignal::Abort { job_id, .. } if *job_id == key)),
        "after 2: the worker was told to abort {key}"
    );
    case.finish().await;
}

#[tokio::test]
async fn the_keep_vm_running_switch_reaches_the_worker_until_the_job_ends() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_job(e1, spec()).await;
    let (key, _) = dispatched(&case).await;
    let id = the_job(&case).await.id;
    case.signals(W1);

    let kept = case
        .scheduler
        .keep_exec_vm_running(id, true)
        .await
        .expect("the switch runs");

    assert!(kept, "after 1: the open job takes the switch");
    assert!(the_job(&case).await.keep_vm_running, "after 1: the job");
    assert!(
        case.signals(W1).iter().any(|s| matches!(
            s,
            SessionSignal::ExecKeepVmRunning { job_id, keep_vm_running: true } if *job_id == key
        )),
        "after 1: the worker of {key} got the switch"
    );

    case.scheduler
        .abort_exec_job(id, false)
        .await
        .expect("the abort runs");
    let refused = !case
        .scheduler
        .keep_exec_vm_running(id, false)
        .await
        .expect("the switch runs");

    assert!(refused, "after 3: a finished job refuses the switch");
    assert!(
        !the_job(&case).await.keep_vm_running,
        "after 3: the finished job dropped the switch"
    );
    case.finish().await;
}

#[tokio::test]
async fn the_keep_vm_running_switch_reaches_a_worker_of_another_instance() {
    let case = with_queued_job(EvaluationId::now_v7(), spec()).await;
    let second = case.second_instance().await;
    second.connect(W2, w_exec(inventory())).await;
    second.assign_exec_jobs().await;
    let key = second
        .request_job(W2, JobKind::Exec)
        .await
        .expect("W2 gets the exec job")
        .job_id()
        .to_owned();
    second.scheduler.handle_exec_started(W2, &key).await;
    second.signals(W2);

    for keep in [true, false] {
        case.scheduler
            .keep_exec_vm_running(the_job(&case).await.id, keep)
            .await
            .expect("the switch runs");
        second
            .scheduler
            .apply_worker_commands()
            .await
            .expect("the requests are applied");

        let signals = second.signals(W2);
        assert!(
            signals.iter().any(|s| matches!(
                s,
                SessionSignal::ExecKeepVmRunning { job_id, keep_vm_running }
                    if *job_id == key && *keep_vm_running == keep
            )),
            "the worker of {key} got the switch {keep}: {signals:?}"
        );
    }
    second
        .scheduler
        .apply_worker_commands()
        .await
        .expect("no request is left");
    assert!(second.signals(W2).is_empty(), "each switch is sent once");

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn a_refused_job_runs_again_once_its_task_switch_is_on() {
    let e1 = EvaluationId::now_v7();
    let retried = ExecSpec {
        retries: 2,
        ..spec()
    };
    let case = with_queued_job(e1, retried).await;
    case.db
        .execute("UPDATE task SET exec_enabled = false")
        .await;
    case.assign_exec_jobs().await;
    let job = the_job(&case).await;
    assert_eq!(
        (job.status, job.message.as_deref()),
        (ExecJobStatus::Failed, Some(DISABLED_FOR_TASK)),
        "after 1: refused"
    );

    let still_off = case.scheduler.run_exec_job(job.id).await.expect("the run");
    assert_eq!(
        still_off,
        Err(RunRefusal::Disabled(DISABLED_FOR_TASK)),
        "after 2: the switch is named"
    );
    assert_eq!(
        the_job(&case).await.status,
        ExecJobStatus::Failed,
        "after 2: the job"
    );

    case.db.execute("UPDATE task SET exec_enabled = true").await;
    let ran = case.scheduler.run_exec_job(job.id).await.expect("the run");
    assert_eq!(ran, Ok(()), "after 3: accepted");
    let queued = the_job(&case).await;
    assert_eq!(
        (
            queued.status,
            queued.message,
            queued.finished_at,
            queued.retries_left
        ),
        (ExecJobStatus::Queued, None, None, 2),
        "after 3: queued like a new job"
    );

    dispatched(&case).await;
    assert_eq!(the_attempt(&case).await.number, 1, "after 4: the attempt");
    case.finish().await;
}

#[tokio::test]
async fn a_failed_job_runs_again_as_its_next_attempt() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_job(e1, spec()).await;
    let (key, assignment) = dispatched(&case).await;
    let job = the_job(&case).await;
    let open = case.scheduler.run_exec_job(job.id).await.expect("the run");
    assert_eq!(open, Err(RunRefusal::Open), "after 1: an open job");

    case.fail(W1, &key, assignment, failure(BuildFailureKind::Permanent))
        .await;
    assert_eq!(
        the_job(&case).await.status,
        ExecJobStatus::Failed,
        "after 2: no retry left"
    );

    let evaluation_statuses = || async {
        case.db
            .rows::<gradient_entity::evaluation::Entity>()
            .await
            .iter()
            .map(|e| e.status)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        evaluation_statuses().await,
        vec![EvaluationStatus::Failed],
        "after 2: the evaluation"
    );

    let ran = case.scheduler.run_exec_job(job.id).await.expect("the run");
    assert_eq!(ran, Ok(()), "after 3: accepted");
    assert_eq!(
        evaluation_statuses().await,
        vec![EvaluationStatus::Building],
        "after 3: the evaluation reopens"
    );
    case.assign_exec_jobs().await;
    case.request_job(W1, JobKind::Exec)
        .await
        .expect("after 4: the job again");
    let mut attempts = case.db.rows::<exec_job_attempt::Entity>().await;
    attempts.sort_by_key(|attempt| attempt.number);
    assert_eq!(
        attempts
            .iter()
            .map(|attempt| (attempt.number, attempt.end_reason))
            .collect::<Vec<_>>(),
        vec![(1, Some(AttemptEndReason::Failed)), (2, None)],
        "after 4: the first attempt stays as history"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_completed_job_run_again_and_aborted_ends_its_evaluation_aborted() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_job(e1, spec()).await;
    let (key, assignment) = dispatched(&case).await;
    let job = the_job(&case).await;
    case.complete(W1, &key, assignment, Vec::new(), 0).await;

    let evaluation_statuses = || async {
        case.db
            .rows::<gradient_entity::evaluation::Entity>()
            .await
            .iter()
            .map(|e| e.status)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        evaluation_statuses().await,
        vec![EvaluationStatus::Completed],
        "after 1: the evaluation"
    );

    let ran = case.scheduler.run_exec_job(job.id).await.expect("the run");
    assert_eq!(ran, Ok(()), "after 2: accepted");
    assert_eq!(
        evaluation_statuses().await,
        vec![EvaluationStatus::Building],
        "after 2: the evaluation reopens"
    );

    let aborted = case
        .scheduler
        .abort_exec_job(job.id, false)
        .await
        .expect("abort");
    assert!(aborted, "after 3: the job is aborted");
    assert_eq!(
        evaluation_statuses().await,
        vec![EvaluationStatus::Aborted],
        "after 3: the evaluation"
    );
    case.finish().await;
}

const EVALUATOR: &str = "we";
const SECOND_ATTR: &str = "apps.x86_64-linux.b";

pub(super) fn pre_warms(signals: &[SessionSignal]) -> Vec<u32> {
    signals
        .iter()
        .filter_map(|signal| match signal {
            SessionSignal::PreWarmVms { count, .. } => Some(*count),
            _ => None,
        })
        .collect()
}

fn exec_root() -> DiscoveredDerivation {
    DiscoveredDerivation {
        exec: Some(spec()),
        ..with_attr(with_output(drv(A, &[]), A_OUT), ATTR)
    }
}

fn queued_evaluation_with_a_cached_program(evaluation: EvaluationId) -> Shape {
    let program = test_derivation_store_file_name(&exec_root());
    shape()
        .evalq(evaluation)
        .derivation(&program)
        .inputs_recorded()
        .probed()
        .drv_cached()
        .output(A_OUT)
        .build_status(BuildStatus::Completed)
        .cached_output(&program)
}

async fn exec_recorded_mid_stream(
    case: &SchedulerCase,
    evaluation: EvaluationId,
) -> (String, DispatchedJobId) {
    case.db.execute("UPDATE task SET exec_enabled = true").await;
    case.connect(W1, w_exec(inventory())).await;
    case.connect(EVALUATOR, w_all()).await;
    let assignment = case.evalrun(EVALUATOR, evaluation).await;
    let key = eval_key(evaluation);
    case.advance_evaluation(EVALUATOR, &key, EvaluationStatus::EvaluatingDerivation)
        .await;
    case.signals(W1);
    case.write_drv_nar_to_seeded_content_variant_object_key(&exec_root())
        .await;
    case.assert_report_eval_result_matches_seeded_derivations_and_row_count_unchanged(
        EVALUATOR,
        &key,
        vec![exec_root()],
    )
    .await;
    (key, assignment)
}

#[tokio::test]
async fn an_exec_entry_point_recorded_mid_stream_sends_pre_warm_vms() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(queued_evaluation_with_a_cached_program(e1)).await;

    exec_recorded_mid_stream(&case, e1).await;

    assert_eq!(pre_warms(&case.signals(W1)), vec![1], "after 1: W1");
    case.finish().await;
}

#[tokio::test]
async fn a_job_waiting_for_its_build_counts_and_dispatch_drops_it() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(queued_evaluation_with_a_cached_program(e1)).await;
    let (key, assignment) = exec_recorded_mid_stream(&case, e1).await;
    case.signals(W1);

    case.complete(EVALUATOR, &key, assignment, Vec::new(), 0)
        .await;
    case.settled().await;
    assert_eq!(
        the_job(&case).await.status,
        ExecJobStatus::Created,
        "after 1: the job waits for its build"
    );
    case.scheduler.refresh_pre_warm().await;
    assert!(
        pre_warms(&case.signals(W1)).is_empty(),
        "after 1: the count stays 1"
    );

    case.assign_exec_jobs().await;
    case.request_job(W1, JobKind::Exec)
        .await
        .expect("after 2: W1 gets the exec job");
    case.assign_exec_jobs().await;

    assert_eq!(
        pre_warms(&case.signals(W1)).last(),
        Some(&0),
        "after 2: the dispatched job counts nowhere"
    );
    case.finish().await;
}

#[tokio::test]
async fn an_aborted_evaluation_drops_its_exec_jobs() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(queued_evaluation_with_a_cached_program(e1)).await;
    exec_recorded_mid_stream(&case, e1).await;
    case.signals(W1);

    case.abort_evaluation(e1).await;

    assert_eq!(pre_warms(&case.signals(W1)), vec![0], "after 1: W1");
    case.finish().await;
}

#[tokio::test]
async fn a_custom_image_or_finished_job_counts_nowhere() {
    let e1 = EvaluationId::now_v7();
    let spec = serde_json::to_string(&spec()).expect("the spec encodes");
    let shape = exec_shape(e1).entry_point(SECOND_ATTR);
    let case = SchedulerCase::start_then(shape, async |case| {
        case.db
            .execute(&format!("UPDATE entry_point SET exec = '{spec}'::jsonb"))
            .await;
        case.db
            .execute(&format!(
                "INSERT INTO exec_job (id, evaluation, entry_point, program_derivation, \
                 image_derivation, requirement, spec, retries_left, status, created_at) \
                 SELECT gen_random_uuid(), e.evaluation, e.id, e.derivation, \
                 CASE WHEN e.eval = '{ATTR}' THEN e.derivation END, jsonb_build_object('architecture', 'x86_64-linux'), e.exec, 0, \
                 CASE WHEN e.eval = '{ATTR}' THEN 0 ELSE 3 END, now() AT TIME ZONE 'UTC' \
                 FROM entry_point e"
            ))
            .await;
    })
    .await;
    case.connect(W1, w_exec(inventory())).await;

    case.scheduler.refresh_pre_warm().await;

    assert!(
        pre_warms(&case.signals(W1)).is_empty(),
        "after 1: no count for W1"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_reconnected_worker_gets_its_count_again() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_job(e1, spec()).await;
    case.connect(W1, w_exec(inventory())).await;
    assert_eq!(pre_warms(&case.signals(W1)), vec![1], "after 1: W1");

    case.disconnect(W1).await;
    case.connect(W1, w_exec(inventory())).await;

    assert_eq!(pre_warms(&case.signals(W1)), vec![1], "after 2: W1");
    case.finish().await;
}

#[tokio::test]
async fn a_worker_of_another_project_gets_no_count() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_job(e1, spec()).await;

    case.connect_for_projects(W2, w_exec(inventory()), &[ProjectId::now_v7()])
        .await;
    case.connect(W1, w_exec(inventory())).await;

    assert_eq!(pre_warms(&case.signals(W1)), vec![1], "after 1: W1");
    assert!(
        pre_warms(&case.signals(W2)).is_empty(),
        "after 1: no count for W2"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_wrong_sops_recipient_fails_the_job_before_dispatch() {
    let e1 = EvaluationId::now_v7();
    let spec = ExecSpec {
        secrets: vec!["wandb-token".into()],
        sops: vec![SopsFile {
            path: "secrets/train.yaml".into(),
            ciphertext: include_bytes!("../../../gradient-sops/tests/fixtures/other.yaml").to_vec(),
        }],
        ..spec()
    };
    let case = SchedulerCase::start_then(exec_shape(e1), async |case| {
        let (private_key, public_key) =
            gradient_sources::generate_ssh_key(&case.ctx.config.secrets.crypt_file)
                .expect("a project key");
        case.db
            .execute(&format!(
                "UPDATE project SET private_key = '{private_key}', public_key = '{public_key}'"
            ))
            .await;
        seed_queued_job(case, &spec).await;
    })
    .await;
    case.connect(W1, w_exec(inventory())).await;

    case.assign_exec_jobs().await;

    let job = the_job(&case).await;
    assert_eq!(
        (job.status, job.message.as_deref()),
        (
            ExecJobStatus::Failed,
            Some("sops file secrets/train.yaml: not encrypted for the project key")
        ),
        "after 1: the job"
    );
    assert!(
        case.db.rows::<dispatched_job::Entity>().await.is_empty(),
        "after 1: no dispatch"
    );
    case.finish().await;
}

#[tokio::test]
async fn exec_job_program_outside_derivation_outputs_fails_before_dispatch() {
    let e1 = EvaluationId::now_v7();
    let program = format!("/nix/store/{B_OUT}-b/bin/b");
    let spec = ExecSpec {
        program: program.clone(),
        ..spec()
    };
    let case = with_queued_job(e1, spec).await;
    case.connect(W1, w_exec(inventory())).await;

    case.assign_exec_jobs().await;

    let job = the_job(&case).await;
    let expected = format!(
        "program {program} is not inside an output of derivation {}",
        drv_path(A)
    );
    assert_eq!(
        (job.status, job.message.as_deref()),
        (ExecJobStatus::Failed, Some(expected.as_str())),
        "after 1: the job"
    );
    assert!(
        case.db.rows::<dispatched_job::Entity>().await.is_empty(),
        "after 1: no dispatch"
    );
    case.finish().await;
}

#[tokio::test]
async fn refuses_store_path_with_same_hash_but_longer_name_before_dispatch() {
    let e1 = EvaluationId::now_v7();
    let program = format!("/nix/store/{A_OUT}-ab/bin/a");
    let spec = ExecSpec {
        program: program.clone(),
        ..spec()
    };
    let case = with_queued_job(e1, spec).await;
    case.connect(W1, w_exec(inventory())).await;

    case.assign_exec_jobs().await;

    let expected = format!(
        "program {program} is not inside an output of derivation {}",
        drv_path(A)
    );
    let job = the_job(&case).await;
    assert_eq!(
        (job.status, job.message.as_deref()),
        (ExecJobStatus::Failed, Some(expected.as_str())),
        "after 1: the job"
    );
    case.finish().await;
}

#[tokio::test]
async fn program_in_second_output_is_dispatched() {
    let e1 = EvaluationId::now_v7();
    let spec = ExecSpec {
        program: format!("/nix/store/{A_DEV}-a-dev/bin/a"),
        ..spec()
    };
    let shape = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(A)
        .inputs_recorded()
        .probed()
        .drv_cached()
        .entry_point(ATTR)
        .job()
        .output(A_OUT)
        .named_output(A_DEV, "dev")
        .build_status(BuildStatus::Completed)
        .cached_path(A_OUT, "a")
        .cached_path(A_DEV, "a-dev");
    let case = SchedulerCase::start_then(shape, async |case| {
        seed_queued_job(case, &spec).await;
    })
    .await;

    dispatched(&case).await;

    assert_eq!(
        the_job(&case).await.status,
        ExecJobStatus::Starting,
        "after 1: the job"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_job_with_a_project_secret_fails_before_dispatch_when_project_credentials_are_not_allowed()
 {
    let e1 = EvaluationId::now_v7();
    let spec = ExecSpec {
        secrets: vec!["wandb-token".into()],
        ..spec()
    };
    let case = SchedulerCase::start_then(
        exec_shape(e1).mark_not_allowed_project_credentials(),
        async |case| seed_queued_job(case, &spec).await,
    )
    .await;
    case.connect(W1, w_exec(inventory())).await;

    case.assign_exec_jobs().await;

    let job = the_job(&case).await;
    let refusal = crate::exec_secrets::SecretResolutionError::ProjectSecretsNotAllowedForUnapprovedForkPullRequest
        .to_string();
    assert_eq!(
        (job.status, job.message.as_deref()),
        (ExecJobStatus::Failed, Some(refusal.as_str())),
        "after 1: the job"
    );
    assert!(
        refusal.contains("`/gradient run <full 40-character commit hash>`"),
        "after 1: the refusal names a command that runs the commit: {refusal}"
    );
    assert!(
        case.db.rows::<dispatched_job::Entity>().await.is_empty(),
        "after 1: no dispatch"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_job_of_an_unapproved_fork_with_mounts_or_an_image_fails_before_dispatch() {
    for spec in [
        ExecSpec {
            mounts: Some(vec!["data".into()]),
            ..spec()
        },
        ExecSpec {
            image: Some("custom".into()),
            ..spec()
        },
    ] {
        let case = SchedulerCase::start_then(
            exec_shape(EvaluationId::now_v7()).mark_not_allowed_project_credentials(),
            async |case| seed_queued_job(case, &spec).await,
        )
        .await;
        case.connect(W1, w_exec(inventory())).await;

        case.assign_exec_jobs().await;

        let job = the_job(&case).await;
        let refusal = crate::exec_secrets::SecretResolutionError::ProjectHostMountsDevicesAndImagesNotAllowedForUnapprovedForkPullRequest
            .to_string();
        assert_eq!(
            (job.status, job.message.as_deref()),
            (ExecJobStatus::Failed, Some(refusal.as_str()))
        );
        assert!(case.db.rows::<dispatched_job::Entity>().await.is_empty());
        case.finish().await;
    }
}
#[tokio::test]
async fn a_requeued_job_carries_its_last_phase_to_the_next_attempt() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_job(e1, spec()).await;
    let (key, _) = dispatched(&case).await;
    case.scheduler
        .handle_exec_phase(W1, &key, "epoch-3".into(), b"ckpt".to_vec(), false)
        .await;

    case.disconnect(W1).await;
    case.connect(W2, w_exec(inventory())).await;
    case.assign_exec_jobs().await;
    let assignment = case
        .request_job(W2, JobKind::Exec)
        .await
        .expect("after 1: the job reaches W2");

    let Job::Exec(job) = assignment.job else {
        panic!("after 1: an exec job")
    };
    assert_eq!(
        (job.context.last_phase, job.attempt),
        (
            Some(Phase {
                name: "epoch-3".into(),
                payload: b"ckpt".to_vec()
            }),
            2
        ),
        "after 1: the second attempt starts from the phase"
    );
    case.finish().await;
}

fn sample_resource_usage_window_message(sequence: u32) -> ExecMetrics {
    ExecMetrics {
        sequence,
        window_ms: 10_000,
        cpu_avg: 1.5,
        cpu_max: 2.0,
        ram_avg_bytes: 1 << 20,
        ram_max_bytes: 2 << 20,
        ram_total_bytes: 8 << 20,
        disk_max_bytes: 3 << 20,
        disk_total_bytes: 16 << 20,
    }
}

#[tokio::test]
async fn a_usage_window_for_the_running_attempt_is_stored() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_job(e1, spec()).await;
    let (key, _) = dispatched(&case).await;

    case.scheduler
        .record_exec_usage_window(W1, &key, sample_resource_usage_window_message(0))
        .await;

    let windows = case.db.rows::<exec_job_metric::Entity>().await;
    let attempt = the_attempt(&case).await;
    assert_eq!(
        windows
            .iter()
            .map(|w| (w.attempt, w.exec_job, w.sequence, w.cpu_max))
            .collect::<Vec<_>>(),
        vec![(attempt.id, attempt.exec_job, 0, 2.0)],
        "after 1: one window of the attempt"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_usage_window_from_another_worker_is_dropped() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_job(e1, spec()).await;
    let (key, _) = dispatched(&case).await;

    case.scheduler
        .record_exec_usage_window(W2, &key, sample_resource_usage_window_message(0))
        .await;

    assert!(
        case.db.rows::<exec_job_metric::Entity>().await.is_empty(),
        "after 1: nothing stored"
    );
    case.finish().await;
}

const CONTINUED_ATTR: &str = "packages.x86_64-linux.b";

async fn with_queued_continuation(evaluation: EvaluationId) -> SchedulerCase {
    let case = with_queued_job(evaluation, spec()).await;
    case.db
        .execute(&format!(
            "INSERT INTO exec_job_continuation \
             (exec_job, evaluation, attributes, status, created_at, updated_at) \
             SELECT id, evaluation, '[\"{CONTINUED_ATTR}\"]'::jsonb, {queued}, \
             now() AT TIME ZONE 'UTC', now() AT TIME ZONE 'UTC' FROM exec_job",
            queued = i16::from(ContinuationStatus::Queued),
        ))
        .await;
    case
}

async fn dispatched_continuation(case: &SchedulerCase) -> Assignment {
    case.connect(W1, w_all()).await;
    case.assign_queued_evals().await;
    case.request_job(W1, JobKind::Flake)
        .await
        .expect("the continuation eval job")
}

#[tokio::test]
async fn a_continuation_taken_by_another_instance_leaves_the_queue() {
    let case = with_queued_continuation(EvaluationId::now_v7()).await;
    let second = case.second_instance().await;
    case.assign_queued_evals().await;
    let taken = dispatched_continuation(&second).await;
    assert!(case.pending(taken.job_id()).await);

    case.assign_queued_evals().await;

    assert!(!case.pending(taken.job_id()).await);
    second.signals(W1);
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn a_queued_continuation_is_dispatched_as_an_eval_job_of_its_evaluation() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_continuation(e1).await;
    case.db
        .execute(
            "UPDATE evaluation SET repository = 'https://example.com/r?dir=nix/hosts', \
             flake_source = '/nix/store/00000000000000000000000000000000-source'",
        )
        .await;

    let assignment = dispatched_continuation(&case).await;

    let exec_job = the_job(&case).await.id;
    let Job::Flake(flake) = &assignment.job else {
        panic!("after 1: a flake job")
    };
    assert_eq!(
        flake.flake_dir.as_deref(),
        Some("nix/hosts"),
        "after 1: the flake directory"
    );
    assert_eq!(
        flake.project_id,
        Some(case.db.project_of(e1).await.to_string()),
        "after 1: the project"
    );
    assert_eq!(
        flake.wildcards,
        vec![CONTINUED_ATTR.to_owned()],
        "after 1: the wildcards"
    );
    let source = case
        .db
        .texts("SELECT COALESCE(flake_source, repository) FROM evaluation")
        .await;
    assert!(
        matches!(&flake.source, FlakeSource::Cached { store_path, .. } if [store_path.clone()] == source.as_slice()),
        "after 1: the source {:?} is the evaluation's source {source:?}",
        flake.source
    );
    let rows = case.db.rows::<dispatched_job::Entity>().await;
    assert_eq!(
        rows.iter()
            .map(|r| (r.job_id.clone(), r.evaluation_id))
            .collect::<Vec<_>>(),
        vec![(Some(format!("continue:{exec_job}")), e1)],
        "after 1: the dispatched row"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_queued_continuation_is_dispatched_while_its_evaluation_is_waiting() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_continuation(e1).await;
    case.db
        .execute(&format!(
            "UPDATE evaluation SET status = {}, waiting_reason = '{}'::jsonb",
            i32::from(EvaluationStatus::Waiting),
            WaitingReason::graph_stuck(1).to_json(),
        ))
        .await;

    case.connect(W1, w_all()).await;
    case.assign_queued_evals().await;

    assert!(
        case.request_job(W1, JobKind::Flake).await.is_some(),
        "after 1: the waiting evaluation's continuation is dispatched"
    );
    case.finish().await;
}

async fn with_unsaved_continuation(attempts: i16) -> SchedulerCase {
    let case = with_queued_continuation(EvaluationId::now_v7()).await;
    case.db
        .execute(&format!(
            "UPDATE exec_job_continuation SET evaluation_save_attempts = {attempts}, \
             updated_at = now() AT TIME ZONE 'UTC' - interval '1 hour'"
        ))
        .await;
    case
}

async fn continuation_status(case: &SchedulerCase) -> ContinuationStatus {
    case.db.rows::<exec_job_continuation::Entity>().await[0].status
}

#[tokio::test]
async fn the_watchdog_saves_an_unsaved_continuation_again() {
    let case = with_unsaved_continuation(2).await;

    case.connect(W1, w_all()).await;
    case.assign_queued_evals().await;
    assert!(
        case.request_job(W1, JobKind::Flake).await.is_none(),
        "after 1: the evaluation job is not dispatched again"
    );

    case.eval_completion_watchdog().await;
    assert_eq!(
        continuation_status(&case).await,
        ContinuationStatus::Done,
        "after 2: the continuation"
    );
    case.finish().await;
}

#[tokio::test]
async fn the_watchdog_fails_a_continuation_after_its_last_save_attempt() {
    let case = with_unsaved_continuation(3).await;

    case.eval_completion_watchdog().await;

    assert_eq!(
        continuation_status(&case).await,
        ContinuationStatus::Failed,
        "after 1: the continuation"
    );
    case.finish().await;
}

#[tokio::test]
async fn continuation_claim_requires_queued_row() {
    let case = with_queued_continuation(EvaluationId::now_v7()).await;
    case.connect(W1, w_all()).await;
    case.assign_queued_evals().await;
    case.db
        .execute(&format!(
            "UPDATE exec_job_continuation SET status = {}",
            i16::from(ContinuationStatus::Done),
        ))
        .await;

    assert!(
        case.request_job(W1, JobKind::Flake).await.is_none(),
        "after 1: the finished continuation is not dispatched again"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_finished_continuation_job_ends_the_continuation_not_the_stream() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_continuation(e1).await;
    let assignment = dispatched_continuation(&case).await;
    let key = assignment.job_id().to_owned();
    case.report_eval_result(
        W1,
        &key,
        vec![with_attr(with_output(drv(B, &[]), B_OUT), CONTINUED_ATTR)],
    )
    .await;

    case.complete(W1, &key, assignment.assignment_id(), Vec::new(), 0)
        .await;

    let continuations = case.db.rows::<exec_job_continuation::Entity>().await;
    assert_eq!(
        continuations.iter().map(|c| c.status).collect::<Vec<_>>(),
        vec![ContinuationStatus::Done],
        "after 1: the continuation"
    );
    assert_eq!(
        case.db
            .rows::<gradient_entity::evaluation::Entity>()
            .await
            .iter()
            .map(|e| e.status)
            .collect::<Vec<_>>(),
        vec![EvaluationStatus::Building],
        "after 1: build b keeps the evaluation building"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_continuation_that_fails_on_every_attempt_ends_at_the_attempt_limit() {
    let e1 = EvaluationId::now_v7();
    let case = with_queued_continuation(e1).await;
    case.connect(W1, w_all()).await;
    let limit = case.ctx.config.build.max_attempts.get();
    for attempt in 1..=limit {
        case.assign_queued_evals().await;
        let assignment = case
            .request_job(W1, JobKind::Flake)
            .await
            .unwrap_or_else(|| panic!("attempt {attempt} of {limit} is handed out"));
        case.fail(
            W1,
            assignment.job_id(),
            assignment.assignment_id(),
            crate::cases::failure(BuildFailureKind::Transient),
        )
        .await;
    }

    let continuations = case.db.rows::<exec_job_continuation::Entity>().await;
    assert_eq!(
        continuations
            .iter()
            .map(|c| (c.status, c.message.is_some()))
            .collect::<Vec<_>>(),
        vec![(ContinuationStatus::Failed, true)],
    );
    case.assign_queued_evals().await;
    assert!(case.request_job(W1, JobKind::Flake).await.is_none());
    case.finish().await;
}
