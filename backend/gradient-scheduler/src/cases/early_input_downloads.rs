/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;
use std::time::Duration;

use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{CacheId, DispatchedJobId, EvaluationId, ProjectId};
use gradient_fixtures::shape::{Shape, shape};
use gradient_wire::messages::EARLY_INPUT_DOWNLOADS_SINCE;
use gradient_wire::types::{BuildFailureKind, JobKind};

use super::{
    A, A_OUT, ARM, B, B_OUT, C, C_OUT, D, D_OUT, N, N_OUT, P, P_OUT, S, S_OUT, SchedulerCase, X86,
    attr_of, failure, store_path, w_all,
};
use crate::jobs::{AssignmentMessage, EarlyBuildInputDownload};
use crate::loops::{DEPENDENT_BUILDS_RECHECK_INTERVAL, stop_and_request_downloads};

const W1: &str = "w1";
const W2: &str = "w2";

#[derive(Default)]
struct WorkerPassRequest {
    requested: Vec<EarlyBuildInputDownload>,
    stopped: Vec<String>,
}

impl WorkerPassRequest {
    async fn requested_derivation_paths(&self, case: &SchedulerCase) -> Vec<&'static str> {
        let mut paths = Vec::new();
        for download in &self.requested {
            for path in [A, B, C, D, N, P] {
                if download.pending.derivation_build() == Some(case.sb(path).await.id) {
                    paths.push(path);
                }
            }
        }
        paths.sort_unstable();
        paths
    }

    fn download_ids(&self) -> HashSet<String> {
        let ids = self.requested.iter().map(|d| d.download_id.clone());
        ids.collect()
    }

    fn stopped_ids(&self) -> HashSet<String> {
        self.stopped.iter().cloned().collect()
    }
}

async fn run_stop_and_request_pass(case: &SchedulerCase, worker: &str) -> WorkerPassRequest {
    run_pass_for_builds_older_than(case, worker, Duration::ZERO).await
}

async fn run_pass_for_builds_older_than(
    case: &SchedulerCase,
    worker: &str,
    min_build_age: Duration,
) -> WorkerPassRequest {
    let mut searched = case.scheduler.searched_running_builds.lock().await;
    stop_and_request_downloads(&case.scheduler, &mut searched, min_build_age)
        .await
        .expect("the pass succeeds");
    drop(searched);
    case.wait_for_scheduler().await;
    let mut sent = WorkerPassRequest::default();
    for message in case.take_queued_scheduler_messages(worker) {
        match message {
            AssignmentMessage::RequestEarlyInputDownload(download) => {
                sent.requested.push(*download);
            }
            AssignmentMessage::CancelUnstartedJob { job_id, .. } => {
                sent.stopped.push(job_id);
            }
            _ => {}
        }
    }
    sent
}

fn stopped_without_a_pass(case: &SchedulerCase, worker: &str) -> HashSet<String> {
    case.take_queued_scheduler_messages(worker)
        .into_iter()
        .filter_map(|message| match message {
            AssignmentMessage::CancelUnstartedJob { job_id, .. } => Some(job_id),
            _ => None,
        })
        .collect()
}

fn builds(evaluation: EvaluationId, derivations: &[(&str, &str, &[&str])]) -> Shape {
    let mut shape = shape()
        .evaluation(evaluation)
        .evaluation_status(EvaluationStatus::Building);
    for (path, out, inputs) in derivations {
        shape = shape
            .derivation(path)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .job()
            .output(out);
        shape = inputs
            .iter()
            .fold(shape, |shape, input| shape.depends_on(input));
        if inputs.is_empty() {
            shape = shape.build_status(BuildStatus::Queued);
        }
    }
    let (last, _, _) = derivations.last().expect("one derivation at least");
    shape.entry_point(&attr_of(last))
}

fn chain(evaluation: EvaluationId) -> Shape {
    builds(
        evaluation,
        &[
            (A, A_OUT, &[]),
            (B, B_OUT, &[A]),
            (C, C_OUT, &[B]),
            (D, D_OUT, &[C]),
            (N, N_OUT, &[D]),
            (P, P_OUT, &[N]),
        ],
    )
}

fn two_builds_one_dependent() -> Shape {
    builds(
        EvaluationId::now_v7(),
        &[(A, A_OUT, &[]), (S, S_OUT, &[]), (D, D_OUT, &[A, S])],
    )
}

async fn start_builds(case: &SchedulerCase, worker: &str, limit: u32) -> Vec<DispatchedJobId> {
    case.admit_startable_moves().await;
    let mut assignments = Vec::new();
    for build in case.job_limit(worker, JobKind::Build, limit).await {
        case.report_building(worker, build.job_id()).await;
        assignments.push(build.assignment_id());
    }
    assignments
}

async fn chain_with_running_first_build() -> (SchedulerCase, DispatchedJobId) {
    let case = SchedulerCase::start(chain(EvaluationId::now_v7())).await;
    case.connect(W1, w_all().slots(1)).await;
    let first = start_builds(&case, W1, 1).await[0];
    (case, first)
}

#[tokio::test]
async fn the_inputs_of_four_later_builds_are_requested_once_while_the_first_build_runs() {
    let (case, _) = chain_with_running_first_build().await;

    let sent = run_stop_and_request_pass(&case, W1).await;

    let mut expected = vec![B, C, D, N];
    expected.sort_unstable();
    assert_eq!(sent.requested_derivation_paths(&case).await, expected);
    assert_eq!(sent.download_ids().len(), 4);
    let of_b = case.sb(B).await.id;
    let b = sent
        .requested
        .iter()
        .find(|download| download.pending.derivation_build() == Some(of_b))
        .expect("B waits for A");
    assert_eq!(b.pending_input_paths, [store_path(A_OUT, "a")]);
    for path in [B, C, D, N] {
        let build = case.sb(path).await;
        assert_eq!((build.status, build.attempt), (BuildStatus::Created, 0));
        assert_eq!(case.dispatched_jobs_of(path).await, vec![], "{path}");
    }

    let again = run_stop_and_request_pass(&case, W1).await;

    assert!(again.requested.is_empty() && again.stopped.is_empty());
    case.finish().await;
}

#[tokio::test]
async fn a_build_that_started_just_now_requests_nothing() {
    let (case, _) = chain_with_running_first_build().await;

    let sent = run_pass_for_builds_older_than(&case, W1, Duration::from_secs(600)).await;

    assert!(sent.requested.is_empty());
    case.finish().await;
}

#[tokio::test]
async fn cached_inputs_are_requested_and_outputs_of_waiting_builds_are_not() {
    let source = "x".repeat(32);
    let shape = builds(EvaluationId::now_v7(), &[(A, A_OUT, &[]), (B, B_OUT, &[A])])
        .into_cache(CacheId::now_v7())
        .add_input_source_and_cache_path(&format!("/nix/store/{source}-source"))
        .cached_path(A_OUT, "a")
        .mark_uploaded_by_user();
    let case = SchedulerCase::start(shape).await;
    case.connect(W1, w_all().slots(1)).await;
    case.install_worker_local_store_bloom_filter(W1, &["0".repeat(32).as_str()])
        .await;
    start_builds(&case, W1, 1).await;

    let sent = run_stop_and_request_pass(&case, W1).await;

    let hashes: Vec<&str> = sent.requested[0]
        .input_closure_rows
        .iter()
        .filter(|row| row.derivation.is_none())
        .map(|row| row.hash.as_str())
        .collect();
    assert_eq!(hashes, [source.as_str()]);
    case.finish().await;
}

#[tokio::test]
async fn a_failed_first_build_stops_every_requested_download() {
    let (case, first) = chain_with_running_first_build().await;
    let sent = run_stop_and_request_pass(&case, W1).await;

    let key = case.key(A).await;
    case.fail(W1, &key, first, failure(BuildFailureKind::Permanent))
        .await;
    case.settled().await;
    let after = run_stop_and_request_pass(&case, W1).await;

    assert_eq!(sent.download_ids().len(), 4);
    assert_eq!(after.stopped_ids(), sent.download_ids());
    assert!(after.requested.is_empty());
    case.finish().await;
}

#[tokio::test]
async fn an_aborted_evaluation_stops_every_requested_download() {
    let evaluation = EvaluationId::now_v7();
    let case = SchedulerCase::start(chain(evaluation)).await;
    case.connect(W1, w_all().slots(1)).await;
    start_builds(&case, W1, 1).await;
    let sent = run_stop_and_request_pass(&case, W1).await;

    case.abort_evaluation(evaluation).await;
    let after = run_stop_and_request_pass(&case, W1).await;

    assert_eq!(sent.download_ids().len(), 4);
    assert!(after.stopped_ids().is_superset(&sent.download_ids()));
    case.finish().await;
}

#[tokio::test]
async fn a_build_started_by_another_worker_stops_its_download() {
    let (case, _) = chain_with_running_first_build().await;
    let sent = run_stop_and_request_pass(&case, W1).await;
    let b = case.sb(B).await;
    let download_of_b = sent
        .requested
        .iter()
        .find(|download| download.pending.derivation_build() == Some(b.id))
        .expect("the inputs of B are requested")
        .download_id
        .clone();

    case.db
        .execute(&format!(
            "UPDATE derivation_build SET status = {} WHERE id = '{}'",
            i32::from(BuildStatus::Building),
            b.id
        ))
        .await;
    let after = run_stop_and_request_pass(&case, W1).await;

    assert_eq!(after.stopped, [download_of_b]);
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

#[tokio::test]
async fn after_a_lost_connection_the_worker_that_repeats_the_build_gets_the_inputs() {
    let (case, _) = chain_with_running_first_build().await;
    let before = run_stop_and_request_pass(&case, W1).await;
    assert_eq!(before.requested.len(), 4);

    case.disconnect(W1).await;
    case.settled().await;
    case.requeue_unreclaimed_after(Duration::from_secs(600))
        .await;
    case.connect(W2, w_all().slots(1)).await;
    assert_eq!(start_builds(&case, W2, 1).await.len(), 1);
    let after = run_stop_and_request_pass(&case, W2).await;

    assert_eq!(after.requested.len(), 4);
    assert!(after.download_ids().is_disjoint(&before.download_ids()));
    case.finish().await;
}

#[tokio::test]
async fn a_build_behind_two_running_builds_is_requested_from_one_worker() {
    let case = SchedulerCase::start(two_builds_one_dependent()).await;
    case.connect(W1, w_all().slots(1)).await;
    case.connect(W2, w_all().slots(1)).await;
    assert_eq!(start_builds(&case, W1, 1).await.len(), 1);
    assert_eq!(start_builds(&case, W2, 1).await.len(), 1);

    let on_first = run_stop_and_request_pass(&case, W1).await;
    let on_second = run_stop_and_request_pass(&case, W2).await;

    let requested: Vec<_> = on_first
        .requested
        .iter()
        .chain(&on_second.requested)
        .collect();
    assert_eq!(requested.len(), 1);
    let paths: HashSet<&str> = requested[0]
        .pending_input_paths
        .iter()
        .map(String::as_str)
        .collect();
    let (a, s) = (store_path(A_OUT, "a"), store_path(S_OUT, "s"));
    assert_eq!(paths, HashSet::from([a.as_str(), s.as_str()]));
    case.finish().await;
}

#[tokio::test]
async fn of_two_servers_with_a_running_input_one_requests_the_download() {
    let case = SchedulerCase::start(two_builds_one_dependent()).await;
    case.connect(W1, w_all().slots(1)).await;
    assert_eq!(start_builds(&case, W1, 1).await.len(), 1);
    let second = case.second_instance().await;
    second.connect(W2, w_all().slots(1)).await;
    second.resync_startable_set().await;
    let build = second
        .request_job(W2, JobKind::Build)
        .await
        .expect("the other build is free");
    second.report_building(W2, build.job_id()).await;

    let from_first = run_stop_and_request_pass(&case, W1).await;
    let from_second = run_stop_and_request_pass(&second, W2).await;

    assert_eq!(
        from_first.requested.len() + from_second.requested.len(),
        1,
        "one server requests the inputs of D"
    );
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn a_worker_with_an_older_protocol_gets_no_request() {
    let case = SchedulerCase::start(chain(EvaluationId::now_v7())).await;
    case.connect_old_protocol(W1, w_all().slots(1), EARLY_INPUT_DOWNLOADS_SINCE - 1)
        .await;
    assert_eq!(start_builds(&case, W1, 1).await.len(), 1);

    let sent = run_stop_and_request_pass(&case, W1).await;

    assert!(sent.requested.is_empty());
    case.finish().await;
}

#[tokio::test]
async fn a_worker_without_access_to_the_project_gets_no_request() {
    let (case, _) = chain_with_running_first_build().await;
    case.authorize(W1, &[ProjectId::now_v7()]).await;

    let sent = run_stop_and_request_pass(&case, W1).await;

    assert!(sent.requested.is_empty());
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

#[tokio::test]
async fn a_draining_worker_gets_no_request() {
    let (case, _) = chain_with_running_first_build().await;
    case.draining(W1).await;

    let sent = run_stop_and_request_pass(&case, W1).await;

    assert!(sent.requested.is_empty());
    case.finish().await;
}

#[tokio::test]
async fn lost_project_access_stops_requested_downloads() {
    let (case, _) = chain_with_running_first_build().await;
    let sent = run_stop_and_request_pass(&case, W1).await;
    assert_eq!(sent.download_ids().len(), 4);

    case.authorize(W1, &[ProjectId::now_v7()]).await;

    assert_eq!(stopped_without_a_pass(&case, W1), sent.download_ids());
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

#[tokio::test]
async fn lost_capabilities_stop_requested_downloads() {
    let (case, _) = chain_with_running_first_build().await;
    let sent = run_stop_and_request_pass(&case, W1).await;
    assert_eq!(sent.download_ids().len(), 4);

    case.capabilities(W1, w_all().arch(&[ARM]).slots(1)).await;
    case.wait_for_scheduler().await;

    assert_eq!(stopped_without_a_pass(&case, W1), sent.download_ids());
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

#[tokio::test]
async fn a_worker_that_starts_to_drain_stops_requested_downloads() {
    let (case, _) = chain_with_running_first_build().await;
    let sent = run_stop_and_request_pass(&case, W1).await;
    assert_eq!(sent.download_ids().len(), 4);

    case.draining(W1).await;
    let after = run_stop_and_request_pass(&case, W1).await;

    assert_eq!(after.stopped_ids(), sent.download_ids());
    case.finish().await;
}

#[tokio::test]
async fn a_step_the_first_worker_cannot_build_is_requested_from_the_second() {
    for first_worker_systems in [&[X86, ARM][..], &[X86][..]] {
        let case = SchedulerCase::start(two_builds_one_dependent()).await;
        let d = case.sb(D).await;
        case.db
            .execute(&format!(
                "UPDATE derivation SET architecture = '{ARM}' WHERE id = '{}'",
                d.derivation
            ))
            .await;
        case.connect(W1, w_all().arch(first_worker_systems).slots(1))
            .await;
        assert_eq!(start_builds(&case, W1, 1).await.len(), 1);
        case.connect(W2, w_all().arch(&[X86, ARM]).slots(1)).await;
        assert_eq!(start_builds(&case, W2, 1).await.len(), 1);

        let first = run_stop_and_request_pass(&case, W1).await.requested.len();
        let second = run_stop_and_request_pass(&case, W2).await.requested.len();

        assert_eq!(first + second, 1, "W1 builds {first_worker_systems:?}");
        case.stop_actors_and_delete_test_database_without_final_checks()
            .await;
    }
}

#[tokio::test]
async fn a_restarted_scheduler_core_cancels_the_early_downloads_of_open_sessions() {
    let (case, _) = chain_with_running_first_build().await;
    let sent = run_stop_and_request_pass(&case, W1).await;
    assert_eq!(sent.download_ids().len(), 4);

    case.respawn_core().await;
    case.reattach(W1, &[]).await;
    case.authorize(W1, &[ProjectId::now_v7()]).await;

    let canceled = case
        .take_queued_scheduler_messages(W1)
        .into_iter()
        .filter(|message| matches!(message, AssignmentMessage::CancelEarlyInputDownloads))
        .count();
    assert_eq!(canceled, 1);
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

#[tokio::test]
async fn a_new_connection_has_no_early_downloads_to_cancel() {
    let (case, _) = chain_with_running_first_build().await;

    let canceled = case
        .take_queued_scheduler_messages(W1)
        .into_iter()
        .any(|message| matches!(message, AssignmentMessage::CancelEarlyInputDownloads));

    assert!(!canceled);
    case.finish().await;
}

#[tokio::test]
async fn unsuitable_builds_do_not_hide_a_suitable_one() {
    for (unsuitable, expected) in [(0, 4), (3, 2), (4, 1)] {
        let case = SchedulerCase::start(builds(
            EvaluationId::now_v7(),
            &[
                (A, A_OUT, &[]),
                (B, B_OUT, &[A]),
                (C, C_OUT, &[A]),
                (D, D_OUT, &[A]),
                (N, N_OUT, &[A]),
                (P, P_OUT, &[A]),
                (S, S_OUT, &[B, C, D, N, P]),
            ],
        ))
        .await;
        let a = case.sb(A).await.derivation;
        case.db
            .execute(&format!(
                "UPDATE derivation SET architecture = '{ARM}' WHERE id IN (SELECT derivation \
                 FROM derivation_dependency WHERE dependency = '{a}' \
                 ORDER BY derivation LIMIT {unsuitable})"
            ))
            .await;
        case.connect(W1, w_all().arch(&[X86]).slots(1)).await;
        assert_eq!(start_builds(&case, W1, 1).await.len(), 1);

        let requested = run_stop_and_request_pass(&case, W1).await.requested.len();

        assert_eq!(requested, expected, "{unsuitable} unsuitable builds");
        case.stop_actors_and_delete_test_database_without_final_checks()
            .await;
    }
}

#[tokio::test]
async fn a_dropped_early_download_is_requested_again() {
    let (case, _) = chain_with_running_first_build().await;
    let sent = run_stop_and_request_pass(&case, W1).await;
    let dropped = sent.requested[0].pending.derivation_build();

    let download_id = sent.requested[0].download_id.clone();
    case.scheduler.drop_early_download(W1, download_id).await;
    case.wait_for_scheduler().await;
    expire_searches(&case).await;
    let again = run_stop_and_request_pass(&case, W1).await;

    assert!(again.stopped.is_empty());
    assert_eq!(again.requested.len(), 1);
    assert_eq!(again.requested[0].pending.derivation_build(), dropped);
    case.finish().await;
}

#[tokio::test]
async fn a_failed_search_ends_soon_and_repeats_after_the_recheck_interval() {
    let (case, _) = chain_with_running_first_build().await;
    let lock = sea_orm::TransactionTrait::begin(&case.db.connection())
        .await
        .unwrap();
    let statement = "LOCK TABLE derivation_dependency IN ACCESS EXCLUSIVE MODE";
    sea_orm::ConnectionTrait::execute_unprepared(&lock, statement)
        .await
        .unwrap();

    let mut searched = case.scheduler.searched_running_builds.lock().await;
    let search = stop_and_request_downloads(&case.scheduler, &mut searched, Duration::ZERO);
    let result = tokio::time::timeout(Duration::from_secs(60), search)
        .await
        .expect("a blocked search has a time limit");
    assert!(result.is_err());
    assert_eq!(searched.0.len(), 1, "the failed build counts as searched");
    drop(searched);
    lock.rollback().await.unwrap();

    let sent = run_stop_and_request_pass(&case, W1).await;
    assert!(sent.requested.is_empty());
    expire_searches(&case).await;
    let sent = run_stop_and_request_pass(&case, W1).await;
    assert_eq!(sent.requested.len(), 4);
    case.finish().await;
}

async fn expire_searches(case: &SchedulerCase) {
    let mut searched = case.scheduler.searched_running_builds.lock().await;
    for (_, searched_at) in searched.0.values_mut() {
        *searched_at -= DEPENDENT_BUILDS_RECHECK_INTERVAL;
    }
}

#[tokio::test]
async fn a_running_build_is_searched_again_after_the_recheck_interval() {
    let (case, _) = chain_with_running_first_build().await;
    let b = case.sb(B).await.id;
    let set_wanted =
        |wanted: bool| format!("UPDATE derivation_build SET wanted = {wanted} WHERE id = '{b}'");
    case.db.execute(&set_wanted(false)).await;
    assert!(
        run_stop_and_request_pass(&case, W1)
            .await
            .requested
            .is_empty()
    );

    case.db.execute(&set_wanted(true)).await;
    assert!(
        run_stop_and_request_pass(&case, W1)
            .await
            .requested
            .is_empty()
    );

    expire_searches(&case).await;
    assert_eq!(
        run_stop_and_request_pass(&case, W1).await.requested.len(),
        4
    );
    case.finish().await;
}

#[tokio::test]
async fn the_timer_does_not_wait_for_a_running_search() {
    let (case, _) = chain_with_running_first_build().await;
    let running_search = case.scheduler.searched_running_builds.lock().await;

    tokio::time::timeout(Duration::from_secs(60), case.build_timer_pass(true))
        .await
        .expect("the timer pass ends while a search runs");

    drop(running_search);
    case.finish().await;
}
