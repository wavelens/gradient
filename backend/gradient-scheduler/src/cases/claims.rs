/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::AttemptOutcome;
use gradient_entity::cache_upstream::CacheUpstreamKind;
use gradient_entity::dispatched_job::{DispatchedJobKind, DispatchedJobOutcome};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{CacheId, CacheUpstreamId, EvaluationId, WorkerConnectionId};
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_fixtures::shape::shape;
use gradient_graph::{BuildClaimResult, NarCommit, Transition};
use gradient_pool::ProjectAccess;
use gradient_pool::session_port::SessionSignal;
use gradient_util::telemetry::metric;
use gradient_wire::types::{
    BuildFailureKind, BuildMetrics, BuildRequirement, BuildSpec, BuildSpecKind, FlakeSource,
    FlakeStep, Job, JobKind, JobPhase,
};
use gradient_wire::worker_store_path_bloom_filter::decode_store_path_hash_into_two_u64_words;

use super::throughput::{package_path, ready_builds};
use super::{
    A, A_DEV, A_OUT, ARM, AssignJob, B, B_OUT, C, C_OUT, CaseShapes, D, D_OUT, REPOSITORY,
    SchedulerCase, X, X_OUT, X86, ago, attr_of, build_output, count_of, drv, drv_path, eval_key,
    failure, from_now, is_recent, narinfo, output_nar, span, store_path,
    test_derivation_store_file_name, w_all, w_network_build, with_attr, with_output,
};
use crate::actor::INSUFFICIENT_CAPACITY_REASON;
use crate::jobs::{Assignment, AssignmentMessage, DispatchAction};
use crate::missing_download_paths::StorePathNode;
use crate::test_jobs::{RESTRICTED_WORKER, TRUSTED_KEY, TrustedSubstitutionsOnly};
use gradient_db::scheduling::dependency_graph_load::load_in_flight_evaluations;
use gradient_db::status::build_change;
use gradient_types::CDerivationBuild;
use sea_orm::{ColumnTrait, ConnectionTrait, QueryFilter};
use std::collections::BTreeSet;
use std::sync::Arc;

const W1: &str = "w1";
const W2: &str = "w2";

#[tokio::test]
async fn c01_a_won_claim_opens_the_row_and_the_attempt_and_moves_the_build_to_building() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    assert!(case.pending(&a).await, "after 1: pending(build:A)");
    assert_eq!(case.signals(W1), vec![], "after 1: signals(W1)");
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 1: sb(A).status"
    );
    case.check("step 1").await;

    let assignment = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 4: W1 gets build:A");
    let a1 = assignment.assignment_id();
    assert_eq!(assignment.job_id(), a, "after 4: result.job_id");
    let Job::Compute(build) = &assignment.job else {
        panic!("after 4: a build job, got {:?}", assignment.job);
    };
    assert_eq!(
        build.requirement,
        requirement(X86, &[]),
        "after 4: result.requirement"
    );
    let spec = &build.build;
    let outputs: Vec<&str> = spec.outputs.iter().map(|o| o.path.as_str()).collect();
    assert_eq!(
        (
            spec.build_id.clone(),
            spec.drv_path.clone(),
            spec.kind,
            spec.is_fixed_output,
            outputs,
            spec.timeout_secs,
            spec.max_silent_secs,
        ),
        (
            case.sb(A).await.id.to_string(),
            drv_path(A),
            BuildSpecKind::Build,
            false,
            vec![store_path(A_OUT, "a").as_str()],
            Some(14400),
            Some(3600),
        ),
        "after 4: result.job"
    );
    let rows = case.assignments(&a).await;
    let [row] = rows.as_slice() else {
        panic!("after 4: dj(build:A) has a single row, got {rows:?}");
    };
    assert_eq!(
        (
            row.id,
            row.kind,
            row.evaluation_id,
            row.project,
            row.task,
            row.worker_id.as_str(),
            row.cluster_attempt,
        ),
        (
            a1,
            DispatchedJobKind::Compute,
            e1,
            case.db.project_of(e1).await,
            None,
            W1,
            None,
        ),
        "after 4: dj(build:A)"
    );
    assert!(is_recent(row.dispatched_at), "after 4: dispatched_at ~now");
    assert!(row.ready_at.is_some(), "after 4: ready_at set");
    assert_eq!(
        (row.finished_at, row.outcome),
        (None, None),
        "after 4: open row"
    );
    assert_eq!(
        case.attempts(A)
            .await
            .iter()
            .map(|t| (t.outcome, t.dispatched_job, t.build_started_at.is_some()))
            .collect::<Vec<_>>(),
        vec![(AttemptOutcome::Running, Some(a1), true)],
        "after 4: att(A)"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 4: sb(A).status"
    );
    assert!(!case.pending(&a).await, "after 4: pending(build:A)");
    assert_eq!(
        case.active(&a).await.as_deref(),
        Some(W1),
        "after 4: active(build:A)"
    );
    assert_eq!(
        case.counters(e1).await,
        [1, 1, 0, 0, 1],
        "after 4: counters(E1)"
    );
    case.check("step 4").await;

    let before = (
        case.assignments(&a).await,
        case.attempts(A).await,
        case.sb(A).await,
    );
    case.accept(W1, &a).await;
    let after = (
        case.assignments(&a).await,
        case.attempts(A).await,
        case.sb(A).await,
    );
    assert_eq!(
        after, before,
        "after 5: dj(build:A), att(A), sb(A) unchanged"
    );
    assert_eq!(case.signals(W1), vec![], "after 5: signals(W1)");
    case.check("step 5").await;

    case.report_building(W1, &a).await;

    let attempts = case.attempts(A).await;
    let [attempt] = attempts.as_slice() else {
        panic!("after 6: att(A) has a single row, got {attempts:?}");
    };
    assert_eq!(
        (
            attempt.outcome,
            attempt.dispatched_job,
            attempt.substitute,
            attempt.build_started_at.is_some(),
        ),
        (AttemptOutcome::Running, Some(a1), false, true),
        "after 6: att(A)"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 6: sb(A).status"
    );
    case.check("step 6").await;

    case.finish().await;
}

#[tokio::test]
async fn c03_two_workers_ask_for_the_only_candidate_and_the_loser_idles() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    assert_eq!(case.signals(W1), vec![], "after 1: signals(W1)");
    assert_eq!(case.signals(W2), vec![], "after 1: signals(W2)");
    case.check("step 1").await;

    let won = case.request_job(W1, JobKind::Build).await;
    assert_eq!(
        won.as_ref().map(|j| j.job_id().to_owned()),
        Some(a.clone()),
        "after 2: result.job_id"
    );
    let open = case
        .open_assignment(&a)
        .await
        .expect("after 2: open(build:A)");
    assert_eq!(open.worker_id, W1, "after 2: open(build:A).worker_id");
    case.check("step 2").await;

    let lost = case.request_job(W2, JobKind::Build).await;
    assert!(lost.is_none(), "after 3: result == nothing");
    assert_eq!(
        case.assignments(&a).await.len(),
        1,
        "after 3: dj(build:A) rows"
    );
    assert!(!case.pending(&a).await, "after 3: pending(build:A)");
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn c04_a_row_of_a_second_instance_makes_the_local_claim_lose() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let second = case.second_instance().await;
    case.connect(W1, w_all()).await;
    second.connect(W2, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    second.resync_startable_set().await;
    case.check("step 1").await;
    second.check("step 1").await;

    second
        .request_job(W2, JobKind::Build)
        .await
        .expect("after 2: W2 gets build:A");
    let open = case
        .open_assignment(&a)
        .await
        .expect("after 2: open(build:A)");
    assert_eq!(open.worker_id, W2, "after 2: open(build:A).worker_id");
    assert_eq!(
        case.attempts(A)
            .await
            .iter()
            .map(|t| (t.outcome, t.dispatched_job))
            .collect::<Vec<_>>(),
        vec![(AttemptOutcome::Running, Some(open.id))],
        "after 2: att(A)"
    );
    case.check("step 2").await;
    second.check("step 2").await;

    let attempts_before = case.attempts(A).await;
    let lost = case.request_job(W1, JobKind::Build).await;
    assert!(lost.is_none(), "after 3: result == nothing");
    let rows = case.assignments(&a).await;
    assert!(
        matches!(rows.as_slice(), [row] if row.worker_id == W2),
        "after 3: dj(build:A) has a single row of W2, got {rows:?}"
    );
    assert!(!case.pending(&a).await, "after 3: I1.pending(build:A)");
    assert!(!case.tracked(&a).await, "after 3: I1.tracked(build:A)");
    assert_eq!(
        case.attempts(A).await,
        attempts_before,
        "after 3: att(A) unchanged"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 3: sb(A).status"
    );
    case.check("step 3").await;
    second.check("step 3").await;

    case.resync_startable_set().await;
    assert!(!case.pending(&a).await, "after 4: I1.pending(build:A)");
    case.check("step 4").await;
    second.check("step 4").await;

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn c05_a_lost_claim_moves_on_to_the_next_candidate() {
    let seed = shape()
        .two(EvaluationId::now_v7())
        .add_missing_cached_build_input(B, D, D_OUT);
    let case = SchedulerCase::start(seed).await;
    let second = case.second_instance().await;
    case.connect(W1, w_all()).await;
    second.connect(W2, w_all()).await;
    let (x, y) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    second.resync_startable_set().await;
    case.check("step 1").await;
    second.check("step 1").await;

    let taken = second.request_job(W2, JobKind::Build).await;
    assert_eq!(
        taken.as_ref().map(|j| j.job_id().to_owned()),
        Some(x.clone()),
        "after 2: W2 takes the better scored X"
    );
    let open = case.open_assignment(&x).await.expect("after 2: open(X)");
    assert_eq!(open.worker_id, W2, "after 2: open(X).worker_id");
    case.check("step 2").await;
    second.check("step 2").await;

    let moved = case.request_job(W1, JobKind::Build).await;
    assert_eq!(
        moved.as_ref().map(|j| j.job_id().to_owned()),
        Some(y.clone()),
        "after 3: result.job_id == Y"
    );
    let open = case.open_assignment(&y).await.expect("after 3: open(Y)");
    assert_eq!(open.worker_id, W1, "after 3: open(Y).worker_id");
    assert_eq!(case.assignments(&x).await.len(), 1, "after 3: dj(X) rows");
    assert!(!case.pending(&x).await, "after 3: I1.pending(X)");
    assert!(!case.pending(&y).await, "after 3: I1.pending(Y)");
    for (path, key) in [(A, &x), (B, &y)] {
        let open = case.open_assignment(key).await.map(|row| row.id);
        let attempts: Vec<_> = case
            .attempts(path)
            .await
            .iter()
            .map(|t| (t.outcome, t.dispatched_job))
            .collect();
        assert_eq!(
            attempts,
            vec![(AttemptOutcome::Running, open)],
            "after 3: att({path})"
        );
    }
    case.check("step 3").await;
    second.check("step 3").await;

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn c06_lost_claims_refill_the_worker_until_it_wins_the_fourth() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .one(e1, A, A_OUT)
            .startable(B, B_OUT)
            .startable(C, C_OUT)
            .startable(D, D_OUT)
            .add_missing_cached_build_input(D, X, X_OUT),
    )
    .await;
    let second = case.second_instance().await;
    case.connect(W1, w_all()).await;
    second.connect(W2, w_all().slots(3)).await;
    let lost_keys = vec![case.key(A).await, case.key(B).await, case.key(C).await];
    let remaining = case.key(D).await;
    let all_keys = [lost_keys.clone(), vec![remaining.clone()]].concat();

    case.admit_startable_moves().await;
    second.resync_startable_set().await;
    case.check("step 1").await;
    second.check("step 1").await;

    for _ in 0..3 {
        second
            .request_job(W2, JobKind::Build)
            .await
            .expect("after 2: W2 gets a better scored job");
    }
    let expected_w2: Vec<(String, String)> =
        lost_keys.iter().map(|k| (k.clone(), W2.into())).collect();
    assert_eq!(
        open_rows(&case, &all_keys).await,
        expected_w2,
        "after 2: open rows on W2"
    );
    case.check("step 2").await;
    second.check("step 2").await;

    let moved = case.request_job(W1, JobKind::Build).await;
    assert_eq!(
        taken(moved.as_ref()),
        Some(remaining.clone()),
        "after 3: the fill after each lost claim reaches the remaining key"
    );
    for key in &lost_keys {
        assert!(!case.pending(key).await, "after 3: I1.pending({key})");
    }
    let open = case
        .open_assignment(&remaining)
        .await
        .expect("after 4: open(remaining)");
    assert_eq!(open.worker_id, W1, "after 4: open(remaining).worker_id");
    case.check("step 4").await;
    second.check("step 4").await;

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn c07_a_build_that_left_queued_before_the_claim_hands_out_nothing() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    assert!(case.pending(&a).await, "after 1: pending(build:A)");
    assert_eq!(case.signals(W1), vec![], "after 1: signals(W1)");
    case.check("step 1").await;

    case.demote_path(A).await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Created,
        "after 2: sb(A).status"
    );
    assert_eq!(
        case.counters(e1).await,
        [1, 1, 0, 0, 0],
        "after 2: counters(E1)"
    );
    case.check("step 2").await;

    let refused = case.request_job(W1, JobKind::Build).await;
    assert!(refused.is_none(), "after 3: result == nothing");
    assert_eq!(case.assignments(&a).await, vec![], "after 3: dj(build:A)");
    assert_eq!(case.attempts(A).await, vec![], "after 3: att(A)");
    assert!(!case.pending(&a).await, "after 3: pending(build:A)");
    case.check("step 3").await;

    case.admit_startable_moves().await;
    assert!(!case.pending(&a).await, "after 4: pending(build:A)");
    assert_eq!(case.signals(W1), vec![], "after 4: signals(W1)");
    case.check("step 4").await;

    case.finish().await;
}

#[tokio::test]
async fn c08_an_upstream_hit_before_the_claim_fails_the_build_claim_and_offers_a_substitute() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    let pending = case
        .pending_build_job(&a)
        .await
        .expect("after 1: pending(build:A)");
    assert_eq!(
        pending.job.build.kind,
        BuildSpecKind::Build,
        "after 1: pending kind"
    );
    case.check("step 1").await;

    case.upstream_hits(&[(A_OUT, narinfo(&[]))]).await;
    let build = case.sb(A).await;
    assert_eq!(
        (build.cache_available, build.status),
        (true, BuildStatus::Queued),
        "after 2: sb(A) cache_available and status"
    );
    assert!(
        case.output_of(A, "out").await.external_url.is_some(),
        "after 2: output(A, out).external_url set"
    );
    case.check("step 2").await;

    let refused = case.request_job(W1, JobKind::Build).await;
    assert!(refused.is_none(), "after 3: result == nothing");
    assert_eq!(case.assignments(&a).await, vec![], "after 3: dj(build:A)");
    assert_eq!(case.attempts(A).await, vec![], "after 3: att(A)");
    assert!(!case.pending(&a).await, "after 3: pending(build:A)");
    case.check("step 3").await;

    case.resync_startable_set().await;
    assert!(case.pending(&a).await, "after 4: pending(build:A)");
    case.check("step 4").await;

    let substitute = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 5: W1 gets build:A");
    assert_eq!(
        build_spec(&substitute).kind,
        BuildSpecKind::Substitute,
        "after 5: result.job.kind"
    );
    assert!(
        substitute.pending.direct_inputs().is_empty(),
        "after 5: result.job.direct_inputs"
    );
    assert_eq!(
        case.attempts(A)
            .await
            .iter()
            .map(|t| (t.outcome, t.substitute))
            .collect::<Vec<_>>(),
        vec![(AttemptOutcome::Running, true)],
        "after 5: att(A)"
    );
    assert!(
        case.open_assignment(&a).await.is_some(),
        "after 5: open(build:A)"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 5: sb(A).status"
    );
    case.check("step 5").await;

    case.report_building(W1, &a).await;

    let attempts: Vec<_> = case
        .attempts(A)
        .await
        .into_iter()
        .map(|t| (t.outcome, t.substitute))
        .collect();
    assert_eq!(
        attempts,
        vec![(AttemptOutcome::Running, true)],
        "after 6: att(A)"
    );
    case.check("step 6").await;

    case.finish().await;
}

#[tokio::test]
async fn c09_a_build_aborted_in_the_graph_before_the_claim_is_not_handed_out() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    case.signals(W1);
    case.check("step 1").await;

    let shared_build = case.sb(A).await.id;
    case.transition(Transition::AbortBuild {
        evaluation: e1,
        shared_build,
    })
    .await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Aborted,
        "after 2: sb(A).status"
    );
    assert!(
        case.job(e1, A)
            .await
            .expect("after 2: build_job(E1, A)")
            .aborted,
        "after 2: build_job(E1, A).aborted"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Aborted,
        "after 2: evaluation(E1).status"
    );
    assert_eq!(
        case.counters(e1).await,
        [1, 0, 1, 0, 0],
        "after 2: counters(E1)"
    );
    case.check("step 2").await;

    let refused = case.request_job(W1, JobKind::Build).await;
    assert!(refused.is_none(), "after 3: result == nothing");
    assert_eq!(case.assignments(&a).await, vec![], "after 3: dj(build:A)");
    assert_eq!(case.attempts(A).await, vec![], "after 3: att(A)");
    assert!(!case.pending(&a).await, "after 3: pending(build:A)");
    case.check("step 3").await;

    case.admit_startable_moves().await;
    assert!(!case.pending(&a).await, "after 4: pending(build:A)");
    assert_eq!(case.signals(W1), vec![], "after 4: signals(W1)");
    case.check("step 4").await;

    case.finish().await;
}

#[tokio::test]
async fn c10_an_eval_claim_after_an_abort_on_the_second_instance_writes_no_row() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1)).await;
    let second = case.second_instance().await;
    case.connect(W1, w_all()).await;
    let key = eval_key(e1);

    case.assign_queued_evals().await;
    assert!(case.pending(&key).await, "after 1: I1.pending(eval:E1)");
    assert_eq!(case.signals(W1), vec![], "after 1: signals(W1)");
    case.check("step 1").await;
    second.check("step 1").await;

    second.abort_evaluation(e1).await;
    let evaluation = case.evaluation(e1).await;
    assert_eq!(
        evaluation.status,
        EvaluationStatus::Aborted,
        "after 2: evaluation(E1).status"
    );
    assert!(
        evaluation.finished_at.is_some(),
        "after 2: evaluation(E1).finished_at set"
    );
    case.check("step 2").await;
    second.check("step 2").await;

    let refused = case.request_job(W1, JobKind::Flake).await;
    assert!(refused.is_none(), "after 3: result == nothing");
    assert_eq!(case.assignments(&key).await, vec![], "after 3: dj(eval:E1)");
    assert!(!case.pending(&key).await, "after 3: I1.pending(eval:E1)");
    case.check("step 3").await;
    second.check("step 3").await;

    case.assign_queued_evals().await;
    assert!(!case.pending(&key).await, "after 4: I1.pending(eval:E1)");
    assert_eq!(case.signals(W1), vec![], "after 4: signals(W1)");
    case.check("step 4").await;
    second.check("step 4").await;

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn c11_a_won_eval_claim_writes_the_row_and_leaves_the_evaluation_queued() {
    let e1 = EvaluationId::now_v7();
    let case =
        SchedulerCase::start(shape().evalq(e1).commit_hash(&[0xc1; 20]).wildcard("pkg.*")).await;
    case.connect(W1, w_all()).await;
    let key = eval_key(e1);

    case.assign_queued_evals().await;
    assert!(case.pending(&key).await, "after 1: pending(eval:E1)");
    case.check("step 1").await;

    let assignment = case
        .request_job(W1, JobKind::Flake)
        .await
        .expect("after 2: W1 gets eval:E1");
    let a1 = assignment.assignment_id();
    assert_eq!(assignment.job_id(), key, "after 2: result.job_id");
    let Job::Flake(flake) = &assignment.job else {
        panic!("after 2: a flake job, got {:?}", assignment.job);
    };
    assert_eq!(
        (
            flake.steps.clone(),
            flake.source.clone(),
            flake.wildcards.clone(),
            flake.input_overrides.clone(),
            flake.input_update.clone(),
        ),
        (
            vec![
                FlakeStep::FetchFlake,
                FlakeStep::EvaluateFlake,
                FlakeStep::EvaluateDerivations,
            ],
            FlakeSource::Repository {
                url: REPOSITORY.into(),
                commit: "c1".repeat(20),
                fetch_submodules: false,
            },
            vec!["pkg.*".to_owned()],
            Vec::new(),
            None,
        ),
        "after 2: result.job"
    );
    let rows = case.assignments(&key).await;
    let [row] = rows.as_slice() else {
        panic!("after 2: dj(eval:E1) has a single row, got {rows:?}");
    };
    assert_eq!(
        (
            row.id,
            row.kind,
            row.evaluation_id,
            row.project,
            row.task,
            row.worker_id.as_str(),
            row.outcome,
        ),
        (
            a1,
            DispatchedJobKind::Eval,
            e1,
            case.db.project_of(e1).await,
            Some(case.db.task_of(e1).await),
            W1,
            None,
        ),
        "after 2: dj(eval:E1)"
    );
    let evaluation = case.evaluation(e1).await;
    assert_eq!(
        (evaluation.status, evaluation.fetch_started_at),
        (EvaluationStatus::Queued, None),
        "after 2: evaluation(E1) status and fetch_started_at"
    );
    case.check("step 2").await;

    case.report_status(W1, &key, EvaluationStatus::Fetching)
        .await;
    let reported = case.evaluation(e1).await;
    assert_eq!(
        reported.status,
        EvaluationStatus::Fetching,
        "after 3: evaluation(E1).status"
    );
    assert!(
        reported.fetch_started_at.is_some(),
        "after 3: fetch_started_at set"
    );
    assert!(
        reported.updated_at > evaluation.updated_at,
        "after 3: updated_at moved"
    );
    assert_eq!(reported.waiting_reason, None, "after 3: waiting_reason");
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn c12_a_reject_closes_the_row_and_returns_the_job_to_every_worker() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    case.check("step 1").await;

    let a1 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 2: W1 gets build:A")
        .assignment_id();
    case.check("step 2").await;

    assert!(!case.pending(&a).await, "after 3: pending(build:A)");
    case.check("step 3").await;

    case.reject(W1, &a).await;
    let rows = case.assignments(&a).await;
    let [row] = rows.as_slice() else {
        panic!("after 4: dj(build:A) has a single row, got {rows:?}");
    };
    assert_eq!(
        (row.id, row.outcome),
        (a1, Some(DispatchedJobOutcome::Abandoned)),
        "after 4: dj(build:A)"
    );
    assert!(row.finished_at.is_some(), "after 4: finished_at set");
    assert_eq!(
        case.attempt_outcomes(A).await,
        vec![AttemptOutcome::Aborted],
        "after 4: att(A)"
    );
    assert!(case.pending(&a).await, "after 4: pending(build:A)");
    assert_eq!(case.active(&a).await, None, "after 4: active(build:A)");
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 4: sb(A).status"
    );
    assert_eq!(
        case.counters(e1).await,
        [1, 1, 0, 1, 0],
        "after 4: counters(E1)"
    );
    case.check("step 4").await;

    assert!(case.pending(&a).await, "after 5: pending(build:A)");
    case.check("step 5").await;

    let retaken = case
        .request_job(W2, JobKind::Build)
        .await
        .expect("after 6: W2 gets build:A");
    let a2 = retaken.assignment_id();
    assert_eq!(retaken.job_id(), a, "after 6: result.job_id");
    assert_ne!(a2, a1, "after 6: a2 != a1");
    let rows: Vec<_> = case
        .assignments(&a)
        .await
        .into_iter()
        .map(|r| (r.id, r.outcome, r.worker_id))
        .collect();
    assert_eq!(
        rows,
        vec![
            (a1, Some(DispatchedJobOutcome::Abandoned), W1.to_owned()),
            (a2, None, W2.to_owned()),
        ],
        "after 6: dj(build:A)"
    );
    assert_eq!(
        case.attempt_outcomes(A).await,
        vec![AttemptOutcome::Aborted, AttemptOutcome::Running],
        "after 6: att(A)"
    );
    case.check("step 6").await;

    case.report_building(W2, &a).await;

    let running: Vec<_> = case
        .attempts(A)
        .await
        .into_iter()
        .filter(|t| t.outcome == AttemptOutcome::Running)
        .map(|t| t.dispatched_job)
        .collect();
    assert_eq!(running, vec![Some(a2)], "after 7: Running rows of att(A)");
    case.check("step 7").await;

    case.finish().await;
}

#[tokio::test]
async fn c13_eight_picked_builds_are_claimed_together_and_the_aborted_one_is_not_sent() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(ready_builds(shape(), e1, 9)).await;
    case.connect(W1, w_all().slots(9)).await;
    case.admit_startable_moves().await;
    let picked = picked_build_assignments(&case, W1, 9).await;
    assert_eq!(picked.len(), 9, "the fill picks all nine builds");
    let aborted_path = package_path('a', 4);
    let aborted_key = case.key(&aborted_path).await;
    let shared_build = case.sb(&aborted_path).await.id;
    case.transition(Transition::AbortBuild {
        evaluation: e1,
        shared_build,
    })
    .await;

    let connection = worker_connection_id(&case, W1);
    let results = case
        .scheduler
        .claim_picked_builds(W1, connection, picked)
        .await
        .ok()
        .expect("the claim batch is written");

    assert_eq!(
        results
            .iter()
            .filter(|(_, r)| *r == BuildClaimResult::Claimed)
            .count(),
        8
    );
    let aborted: Vec<&str> = results
        .iter()
        .filter(|(_, r)| *r == BuildClaimResult::BuildAborted)
        .map(|(a, _)| a.job_id())
        .collect();
    assert_eq!(aborted, vec![aborted_key.as_str()]);
    assert_eq!(case.sb(&aborted_path).await.status, BuildStatus::Aborted);
    assert!(case.open_assignment(&aborted_key).await.is_none());
    assert_eq!(
        count_of(
            case.scheduler.minute_stats,
            metric::ABANDONED_DISPATCH_CLAIMS,
            "aborted"
        ),
        1
    );
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

#[tokio::test]
async fn c14_an_abort_after_the_claim_cancels_the_job() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    let job_key = case.key(A).await;
    case.admit_startable_moves().await;
    let one = picked_build_assignments(&case, W1, 1).await;
    case.signals(W1);

    let connection = worker_connection_id(&case, W1);
    case.scheduler
        .claim_picked_builds(W1, connection, one)
        .await
        .ok()
        .expect("the claim batch is written");
    assert_eq!(case.sb(A).await.status, BuildStatus::Building);
    case.abort_build(e1, A)
        .await
        .expect("the abort is accepted");
    case.settled().await;

    assert_eq!(case.sent_to(W1).aborts(), vec![job_key.clone()]);
    assert_eq!(case.sb(A).await.status, BuildStatus::Aborted);
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

#[tokio::test]
async fn c15_a_claim_past_its_budget_is_counted_and_requeued_once() {
    let e1 = EvaluationId::now_v7();
    let mut case = SchedulerCase::start(ready_builds(shape(), e1, 3)).await;
    case.connect(W1, w_all().slots(3)).await;
    case.admit_startable_moves().await;
    let picked = picked_build_assignments(&case, W1, 3).await;
    assert_eq!(picked.len(), 3, "the fill picks all three builds");
    let path = package_path('a', 0);
    let job_key = case.key(&path).await;

    case.scheduler.update_job_limit(W1, JobKind::Build, 0).await;
    case.graph_writer_down().await;
    let heartbeat_timeout = case.set_worker_heartbeat_timeout(2);
    let stats = case.scheduler.minute_stats;
    let before = count_of(stats, metric::ABANDONED_DISPATCH_CLAIMS, "error");
    let claimed = case
        .scheduler
        .claim_assignments_for_worker(W1, picked)
        .await;
    assert!(claimed.is_empty());
    assert_eq!(
        count_of(stats, metric::ABANDONED_DISPATCH_CLAIMS, "error"),
        before + 3
    );
    assert!(
        case.pending(&job_key).await,
        "ClaimFailed returns the job to pending in memory"
    );

    case.set_worker_heartbeat_timeout(heartbeat_timeout);
    case.release_writer().await;
    assert_eq!(case.sb(&path).await.status, BuildStatus::Queued);
    assert_eq!(
        case.attempts(&path).await.last().map(|t| t.outcome),
        Some(AttemptOutcome::Aborted),
        "the late claim committed and its build went back to the queue"
    );
    assert!(case.open_assignment(&job_key).await.is_none());
    let enqueues = count_of(stats, metric::SCHEDULER_MESSAGE_MS, "EnqueueMany");
    case.build_kick_pass().await;
    case.build_kick_pass().await;
    assert_eq!(
        count_of(stats, metric::SCHEDULER_MESSAGE_MS, "EnqueueMany"),
        enqueues + 1,
        "the admission replaces the pending copies of the moved builds once"
    );
    let picked = picked_build_assignments(&case, W1, 3).await;
    let reclaimed = case.claim_picked_assignments(W1, picked).await;
    assert_eq!(reclaimed.len(), 3, "the next fill claims each build once");
    assert_eq!(
        reclaimed.iter().filter(|a| a.job_id() == job_key).count(),
        1
    );
    case.finish().await;
}

#[tokio::test]
async fn c16_a_rejected_assignment_returns_the_build_to_queued_with_an_aborted_attempt() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    let job_key = case.key(A).await;
    case.admit_startable_moves().await;
    case.request_job(W1, JobKind::Build)
        .await
        .expect("W1 gets build:A");
    assert_eq!(case.sb(A).await.status, BuildStatus::Building);

    case.scheduler
        .requeue_unaccepted_assignments(W1, vec![job_key.clone()])
        .await;

    assert_eq!(case.sb(A).await.status, BuildStatus::Queued);
    assert_eq!(
        case.attempts(A).await.last().unwrap().outcome,
        AttemptOutcome::Aborted
    );
    assert!(case.open_assignment(&job_key).await.is_none());
    case.reject(W1, &job_key).await;
    case.check("after the reject").await;
    case.finish().await;
}

#[tokio::test]
async fn claimed_jobs_are_checked_again_after_the_scheduler_did_not_answer() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evaluation(e1).startable(A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    case.admit_startable_moves().await;
    let claimed = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("W1 gets build:A");

    case.stop_core().await;
    let (kept, ()) = tokio::join!(
        biased;
        case.scheduler.keep_still_assigned(W1, vec![claimed]),
        case.start_core()
    );

    assert!(kept.is_empty());
    assert_eq!(case.sb(A).await.status, BuildStatus::Queued);
    case.finish().await;
}

#[tokio::test]
async fn a_claimed_job_taken_back_before_the_send_is_queued_again_and_not_sent() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evaluation(e1).startable(A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    let job_key = case.key(A).await;
    case.admit_startable_moves().await;
    let claimed = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("W1 gets build:A");

    let kept = case.scheduler.keep_still_assigned(W1, vec![claimed]).await;
    assert_eq!(kept.len(), 1);

    case.respawn_core().await;
    let kept = case.scheduler.keep_still_assigned(W1, kept).await;

    assert!(kept.is_empty());
    assert!(case.open_assignment(&job_key).await.is_none());
    assert_eq!(case.sb(A).await.status, BuildStatus::Queued);
    case.finish().await;
}

async fn picked_build_assignments(
    case: &SchedulerCase,
    worker: &str,
    limit: u32,
) -> Vec<Assignment> {
    case.scheduler
        .update_job_limit(worker, JobKind::Build, limit)
        .await;
    case.scheduler.counts().await.expect("the scheduler counts");
    case.drain_picked_assignments(worker)
}

fn worker_connection_id(case: &SchedulerCase, worker: &str) -> WorkerConnectionId {
    *case
        .scheduler
        .worker_connection_ids
        .lock()
        .get(worker)
        .expect("the worker has an open connection")
}

#[tokio::test]
async fn a_lost_claim_removes_a_worker_that_moved_to_another_instance() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let second = case.second_instance().await;
    case.connect(W1, w_all()).await;
    case.admit_startable_moves().await;
    second.connect(W1, w_all()).await;

    let taken = case.request_job(W1, JobKind::Build).await;

    assert!(taken.is_none(), "the moved worker gets no job");
    assert!(case.scheduler.worker_port(W1).await.is_none());
    assert!(second.scheduler.worker_port(W1).await.is_some());
    second.resync_startable_set().await;
    let taken = second.request_job(W1, JobKind::Build).await;
    assert_eq!(
        taken.map(|job| job.job_id().to_owned()),
        Some(case.key(A).await),
        "the new connection of the worker gets the build"
    );
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn c14_admission_enqueues_a_build_that_left_and_reentered_queued_once() {
    let e1 = EvaluationId::now_v7();
    let b_derivation_base_store_path =
        test_derivation_store_file_name(&with_attr(with_output(drv(B, &[]), B_OUT), &attr_of(B)));
    let case = SchedulerCase::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::EvaluatingDerivation)
            .startable(A, A_OUT)
            .startable(&b_derivation_base_store_path, B_OUT),
    )
    .await;
    case.connect(W1, w_all()).await;
    case.idle(W1, JobKind::Build).await;
    let (a, b) = (
        case.key(A).await,
        case.key(&b_derivation_base_store_path).await,
    );

    case.admit_startable_moves().await;
    assert!(case.pending(&a).await, "after 1: pending(build:A)");
    assert!(case.pending(&b).await, "after 1: pending(build:B)");
    case.check("step 1").await;

    case.demote_path(&b_derivation_base_store_path).await;
    assert_eq!(
        case.sb(&b_derivation_base_store_path).await.status,
        BuildStatus::Created,
        "after 2: sb(B).status"
    );
    case.check("step 2").await;

    case.upload_reported_derivation_as_evaluation_project_worker(
        case.db.project_of(e1).await,
        &with_attr(
            with_output(drv(&b_derivation_base_store_path, &[]), B_OUT),
            &attr_of(B),
        ),
    )
    .await;
    assert_eq!(
        case.sb(&b_derivation_base_store_path).await.status,
        BuildStatus::Created,
        "after 3: sb(B).status"
    );
    case.check("step 3").await;

    case.walk_evaluation_derivations_and_wait(
        e1,
        vec![with_attr(
            with_output(drv(&b_derivation_base_store_path, &[]), B_OUT),
            &attr_of(B),
        )],
    )
    .await;
    assert_eq!(
        case.sb(&b_derivation_base_store_path).await.status,
        BuildStatus::Queued,
        "after 4: sb(B).status"
    );
    case.check("step 4").await;

    case.admit_startable_moves().await;
    assert!(case.pending(&b).await, "after 5: pending(build:B)");
    assert!(case.pending(&a).await, "after 5: pending(build:A)");
    case.check("step 5").await;

    case.finish().await;
}

#[tokio::test]
async fn c15_a_resync_drops_unstartable_builds_and_enqueues_startable_ones_again() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let derivation_a_drv_base_store_path =
        test_derivation_store_file_name(&with_attr(with_output(drv(A, &[]), A_OUT), &attr_of(A)));
    let case = SchedulerCase::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::EvaluatingDerivation)
            .startable(&derivation_a_drv_base_store_path, A_OUT)
            .evalq(e2),
    )
    .await;
    let (a, eval) = (
        case.key(&derivation_a_drv_base_store_path).await,
        eval_key(e2),
    );

    case.assign_queued_evals().await;
    case.admit_startable_moves().await;
    assert!(case.pending(&eval).await, "after 1: pending(eval:E2)");
    assert!(case.pending(&a).await, "after 1: pending(build:A)");
    case.check("step 1").await;

    case.demote_path(&derivation_a_drv_base_store_path).await;
    assert_eq!(
        case.sb(&derivation_a_drv_base_store_path).await.status,
        BuildStatus::Created,
        "after 2: sb(A).status"
    );
    case.check("step 2").await;

    case.resync_startable_set().await;
    assert!(!case.pending(&a).await, "after 3: pending(build:A)");
    assert!(case.pending(&eval).await, "after 3: pending(eval:E2)");
    assert_eq!(case.totals().await.pending, 1, "after 3: pending jobs");
    case.check("step 3").await;

    case.upload_reported_derivation_as_evaluation_project_worker(
        case.db.project_of(e1).await,
        &with_attr(
            with_output(drv(&derivation_a_drv_base_store_path, &[]), A_OUT),
            &attr_of(A),
        ),
    )
    .await;
    assert_eq!(
        case.sb(&derivation_a_drv_base_store_path).await.status,
        BuildStatus::Created,
        "after 4: sb(A).status"
    );
    case.check("step 4").await;

    case.walk_evaluation_derivations_and_wait(
        e1,
        vec![with_attr(
            with_output(drv(&derivation_a_drv_base_store_path, &[]), A_OUT),
            &attr_of(A),
        )],
    )
    .await;
    assert_eq!(
        case.sb(&derivation_a_drv_base_store_path).await.status,
        BuildStatus::Queued,
        "after 5: sb(A).status"
    );
    case.check("step 5").await;

    case.resync_startable_set().await;
    assert!(case.pending(&a).await, "after 6: pending(build:A)");
    assert!(case.pending(&eval).await, "after 6: pending(eval:E2)");
    case.check("step 6").await;

    case.finish().await;
}

#[tokio::test]
async fn c16_a_resync_skips_a_build_with_an_open_row_until_the_sweep_frees_it() {
    let case = SchedulerCase::start(
        shape()
            .one(EvaluationId::now_v7(), A, A_OUT)
            .open_assignment(),
    )
    .await;
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;
    let attempts_before = case.attempts(A).await;

    case.resync_startable_set().await;
    assert!(!case.pending(&a).await, "after 1: pending(build:A)");
    assert!(!case.tracked(&a).await, "after 1: tracked(build:A)");
    let open = case
        .open_assignment(&a)
        .await
        .expect("after 1: open(build:A)");
    assert_eq!(open.worker_id, "worker", "after 1: open(build:A).worker_id");
    assert_eq!(case.signals(W1), vec![], "after 1: signals(W1)");
    case.check("step 1").await;

    case.run_closed_worker_job_pass().await;
    let rows = case.assignments(&a).await;
    let [row] = rows.as_slice() else {
        panic!("after 2: dj(build:A) has a single row, got {rows:?}");
    };
    assert_eq!(
        row.outcome,
        Some(DispatchedJobOutcome::Abandoned),
        "after 2: dj(build:A).outcome"
    );
    assert!(
        row.finished_at.is_some_and(is_recent),
        "after 2: finished_at ~now"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 2: sb(A).status"
    );
    assert_eq!(
        case.attempts(A).await,
        attempts_before,
        "after 2: att(A) unchanged"
    );
    case.check("step 2").await;

    case.resync_startable_set().await;
    assert!(case.pending(&a).await, "after 3: pending(build:A)");
    assert_eq!(case.signals(W1), vec![], "after 3: signals(W1)");
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn c17_a_server_drain_buffers_startable_moves_until_it_ends() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;

    case.drain_server(true).await;
    case.check("step 1").await;

    case.admit_startable_moves().await;
    assert!(!case.pending(&a).await, "after 2: pending(build:A)");
    assert_eq!(case.signals(W1), vec![], "after 2: signals(W1)");
    case.check("step 2").await;

    let refused = case.request_job(W1, JobKind::Build).await;
    assert!(refused.is_none(), "after 3: result == nothing");
    assert_eq!(case.assignments(&a).await, vec![], "after 3: dj(build:A)");
    case.check("step 3").await;

    case.drain_server(false).await;
    case.check("step 4").await;

    case.admit_startable_moves().await;
    assert!(case.pending(&a).await, "after 5: pending(build:A)");
    case.check("step 5").await;

    let taken_job = case.request_job(W1, JobKind::Build).await;
    assert_eq!(taken(taken_job.as_ref()), Some(a), "after 6: result.job_id");
    case.check("step 6").await;

    case.finish().await;
}

#[tokio::test]
async fn c18_a_draining_worker_gets_no_offers_no_job_and_no_free_slot() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    let a = case.key(A).await;

    case.draining(W1).await;
    case.check("step 1").await;

    case.admit_startable_moves().await;
    assert!(case.pending(&a).await, "after 2: pending(build:A)");
    assert_eq!(case.signals(W1), vec![], "after 2: signals(W1)");
    assert_eq!(case.signals(W2), vec![], "after 2: signals(W2)");
    case.check("step 2").await;

    let refused = case.request_job(W1, JobKind::Build).await;
    assert!(refused.is_none(), "after 3: result == nothing");
    assert_eq!(
        case.remaining_capacity(W1, JobKind::Build).await,
        0,
        "after 3: remaining_capacity(W1, Build)"
    );
    assert_eq!(case.assignments(&a).await, vec![], "after 3: dj(build:A)");
    case.check("step 3").await;

    let taken_job = case.request_job(W2, JobKind::Build).await;
    assert_eq!(taken(taken_job.as_ref()), Some(a), "after 4: result.job_id");
    case.check("step 4").await;

    case.finish().await;
}

#[tokio::test]
async fn c19_a_worker_with_full_build_slots_is_refused_until_the_completion() {
    let case = SchedulerCase::start(
        shape()
            .two(EvaluationId::now_v7())
            .add_missing_cached_build_input(B, D, D_OUT),
    )
    .await;
    case.connect(W1, w_all().slots(1)).await;
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    case.check("step 1").await;

    let a1 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 2: W1 gets build:A")
        .assignment_id();
    case.check("step 2").await;

    let refused = case.request_job(W1, JobKind::Build).await;
    assert!(refused.is_none(), "after 3: result == nothing");
    assert!(case.pending(&b).await, "after 3: pending(build:B)");
    case.check("step 3").await;

    case.report_building(W1, &a).await;
    case.commit_nar(output_nar(A, A_OUT)).await;
    case.complete(W1, &a, a1, vec![span(JobPhase::Build, 0, 1000)], 1000)
        .await;
    let rows: Vec<_> = case
        .assignments(&a)
        .await
        .into_iter()
        .map(|r| (r.id, r.outcome, r.worker_elapsed_ms))
        .collect();
    assert_eq!(
        rows,
        vec![(a1, Some(DispatchedJobOutcome::Completed), Some(1000))],
        "after 4: dj(build:A)"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Completed,
        "after 4: sb(A).status"
    );
    case.check("step 4").await;

    let next = case.request_job(W1, JobKind::Build).await;
    assert_eq!(taken(next.as_ref()), Some(b), "after 5: result.job_id");
    case.check("step 5").await;

    case.finish().await;
}

#[tokio::test]
async fn c20_an_abort_pending_job_keeps_its_slot_until_the_worker_confirms() {
    let e1 = EvaluationId::now_v7();
    let case =
        SchedulerCase::start(shape().two(e1).add_missing_cached_build_input(B, D, D_OUT)).await;
    case.connect(W1, w_all().slots(1)).await;
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    let a1 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A")
        .assignment_id();
    case.signals(W1);
    case.check("step 1").await;

    case.report_building(W1, &a).await;
    case.check("step 2").await;

    assert!(
        case.abort_build(e1, A).await.is_ok(),
        "after 3: abort_build(E1, A) succeeds"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Aborted,
        "after 3: sb(A).status"
    );
    assert_eq!(
        case.active(&a).await.as_deref(),
        Some(W1),
        "after 3: active(build:A)"
    );
    assert!(
        case.open_assignment(&a).await.is_some(),
        "after 3: open(build:A)"
    );
    let signals = case.signals(W1);
    assert!(
        matches!(signals.as_slice(), [SessionSignal::Abort { job_id, .. }] if *job_id == a),
        "after 3: signals(W1), got {signals:?}"
    );
    case.check("step 3").await;

    let refused = case.request_job(W1, JobKind::Build).await;
    assert!(refused.is_none(), "after 4: result == nothing");
    assert!(case.pending(&b).await, "after 4: pending(build:B)");
    case.check("step 4").await;

    case.fail(
        W1,
        &a,
        a1,
        failure(BuildFailureKind::Aborted)
            .error("aborted by server")
            .spans(vec![span(JobPhase::Build, 0, 10)])
            .elapsed_ms(10),
    )
    .await;
    let rows: Vec<_> = case
        .assignments(&a)
        .await
        .into_iter()
        .map(|r| (r.id, r.outcome))
        .collect();
    assert_eq!(
        rows,
        vec![(a1, Some(DispatchedJobOutcome::Abandoned))],
        "after 5: dj(build:A)"
    );
    assert_eq!(case.active(&a).await, None, "after 5: active(build:A)");
    assert_eq!(
        case.attempts(A).await.first().map(|t| t.outcome),
        Some(AttemptOutcome::Aborted),
        "after 5: att(A)[0].outcome"
    );
    case.check("step 5").await;

    let next = case.request_job(W1, JobKind::Build).await;
    assert_eq!(taken(next.as_ref()), Some(b), "after 6: result.job_id");
    case.check("step 6").await;

    case.finish().await;
}

#[tokio::test]
async fn c21_a_project_restricted_worker_gets_only_its_project_until_the_set_widens() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT).one(e2, B, B_OUT)).await;
    let (p1, p2) = (case.db.project_of(e1).await, case.db.project_of(e2).await);
    case.connect_for_projects(W1, w_all().slots(2), &[p1]).await;
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    case.check("step 1").await;

    let first = case.request_job(W1, JobKind::Build).await;
    assert_eq!(taken(first.as_ref()), Some(a), "after 3: result.job_id");
    case.check("step 3").await;

    let refused = case.request_job(W1, JobKind::Build).await;
    assert!(refused.is_none(), "after 4: result == nothing");
    assert!(case.pending(&b).await, "after 4: pending(build:B)");
    case.check("step 4").await;

    case.authorize(W1, &[p1, p2]).await;
    case.check("step 5").await;

    let widened = case.request_job(W1, JobKind::Build).await;
    assert_eq!(
        taken(widened.as_ref()),
        Some(b.clone()),
        "after 6: result.job_id"
    );
    let open = case
        .open_assignment(&b)
        .await
        .expect("after 6: open(build:B)");
    assert_eq!(open.project, p2, "after 6: open(build:B).project");
    case.check("step 6").await;

    case.finish().await;
}

#[tokio::test]
async fn c22_a_build_needing_a_feature_or_system_waits_for_matching_capabilities() {
    let case = SchedulerCase::start(
        shape()
            .one(EvaluationId::now_v7(), A, A_OUT)
            .feature("kvm")
            .startable(B, B_OUT)
            .system(ARM),
    )
    .await;
    case.connect(W1, w_all()).await;
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    case.check("step 1").await;

    let refused = case.request_job(W1, JobKind::Build).await;
    assert!(refused.is_none(), "after 2: result == nothing");
    assert!(case.pending(&a).await, "after 2: pending(build:A)");
    assert!(case.pending(&b).await, "after 2: pending(build:B)");
    case.check("step 2").await;

    case.capabilities(W1, w_all().features(&["kvm"]).slots(2))
        .await;
    case.check("step 3").await;

    let with_kvm = case.request_job(W1, JobKind::Build).await;
    assert_eq!(
        assigned_job_key_and_build_requirement(with_kvm.as_ref()),
        Some((a, requirement(X86, &["kvm"]))),
        "after 4: result.job_id and requirement"
    );
    case.check("step 4").await;

    case.capabilities(W1, w_all().arch(&[X86, ARM]).features(&["kvm"]).slots(2))
        .await;
    case.check("step 5").await;

    let with_arm = case.request_job(W1, JobKind::Build).await;
    assert_eq!(
        assigned_job_key_and_build_requirement(with_arm.as_ref()),
        Some((b, requirement(ARM, &[]))),
        "after 6: result.job_id and requirement"
    );
    case.check("step 6").await;

    case.finish().await;
}

#[tokio::test]
async fn c23_a_chain_enqueues_the_next_build_once_the_first_completes() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().chain(e1)).await;
    case.connect(W1, w_all()).await;
    case.idle(W1, JobKind::Build).await;
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    assert!(case.pending(&b).await, "after 1: pending(build:B)");
    case.check("step 1").await;

    let b1 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 2: W1 gets build:B")
        .assignment_id();
    case.report_building(W1, &b).await;
    case.commit_nar(output_nar(B, B_OUT)).await;
    case.complete(W1, &b, b1, Vec::new(), 5).await;
    let build_b = case.sb(B).await;
    assert_eq!(
        (build_b.status, build_b.fetchable),
        (BuildStatus::Completed, true),
        "after 4: sb(B)"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 4: sb(A).status"
    );
    assert_eq!(
        case.counters(e1).await,
        [2, 1, 0, 1, 0],
        "after 4: counters(E1)"
    );
    case.check("step 4").await;

    case.admit_startable_moves().await;
    assert!(case.pending(&a).await, "after 5: pending(build:A)");
    assert!(!case.pending(&b).await, "after 5: pending(build:B)");
    case.check("step 5").await;

    case.finish().await;
}

#[tokio::test]
async fn c24_a_capability_update_keeps_running_jobs_and_offers_new_jobs_as_a_delta() {
    let case = SchedulerCase::start(shape().two(EvaluationId::now_v7()).system(ARM)).await;
    case.connect(W1, w_all()).await;
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    let a1 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A")
        .assignment_id();
    case.report_building(W1, &a).await;
    case.check("step 1").await;

    let open_before = case.open_assignment(&a).await;
    case.capabilities(W1, w_all().arch(&[X86, ARM]).slots(2))
        .await;
    assert_eq!(
        case.active(&a).await.as_deref(),
        Some(W1),
        "after 2: active(build:A)"
    );
    assert_eq!(
        case.open_assignment(&a).await,
        open_before,
        "after 2: open(build:A) unchanged"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 2: sb(A).status"
    );
    case.check("step 2").await;

    let second_job = case.request_job(W1, JobKind::Build).await;
    assert_eq!(
        taken(second_job.as_ref()),
        Some(b),
        "after 4: result.job_id"
    );
    case.check("step 4").await;

    case.commit_nar(output_nar(A, A_OUT)).await;
    case.complete(W1, &a, a1, Vec::new(), 5).await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Completed,
        "after 5: sb(A).status"
    );
    let rows: Vec<_> = case
        .assignments(&a)
        .await
        .into_iter()
        .map(|r| (r.id, r.outcome))
        .collect();
    assert_eq!(
        rows,
        vec![(a1, Some(DispatchedJobOutcome::Completed))],
        "after 5: dj(build:A)"
    );
    case.check("step 5").await;

    case.finish().await;
}

#[tokio::test]
async fn c25_a_passthrough_is_a_substitute_job_and_finishes_substituted_without_a_metric() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().passthrough(e1)).await;
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    let substitute = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A");
    let a1 = substitute.assignment_id();
    assert_eq!(
        build_spec(&substitute).kind,
        BuildSpecKind::Substitute,
        "after 1: result.job.kind"
    );
    assert!(
        substitute.pending.direct_inputs().is_empty(),
        "after 1: result.job.direct_inputs"
    );
    assert_eq!(
        case.attempts(A)
            .await
            .iter()
            .map(|t| (t.outcome, t.substitute, t.dispatched_job))
            .collect::<Vec<_>>(),
        vec![(AttemptOutcome::Running, true, Some(a1))],
        "after 1: att(A)"
    );
    case.check("step 1").await;

    case.report_building(W1, &a).await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Building,
        "after 2: sb(A).status"
    );
    let attempts: Vec<_> = case
        .attempts(A)
        .await
        .into_iter()
        .map(|t| (t.outcome, t.substitute))
        .collect();
    assert_eq!(
        attempts,
        vec![(AttemptOutcome::Running, true)],
        "after 2: att(A)"
    );
    assert_eq!(
        case.counters(e1).await,
        [1, 1, 0, 0, 1],
        "after 2: counters(E1)"
    );
    case.check("step 2").await;

    case.report_build_output(
        W1,
        &a,
        vec![build_output(A, A_OUT)],
        true,
        Some(BuildMetrics {
            peak_ram_mb: Some(100),
            ..Default::default()
        }),
    )
    .await;
    assert!(
        case.derivation_metrics(A).await.is_empty(),
        "after 3: derivation_metric of A"
    );
    case.check("step 3").await;

    case.commit_nar(NarCommit {
        producer: case.make_worker_producer_for_evaluation_project(e1).await,
        ..output_nar(A, A_OUT)
    })
    .await;
    case.check("step 4").await;

    case.complete(
        W1,
        &a,
        a1,
        vec![
            span(JobPhase::SubstituteFetch, 0, 200),
            span(JobPhase::NarPush, 200, 300),
        ],
        300,
    )
    .await;
    let build = case.sb(A).await;
    assert_eq!(
        (build.status, build.fetchable),
        (BuildStatus::Substituted, true),
        "after 5: sb(A)"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Completed,
        "after 5: evaluation(E1).status"
    );
    let rows: Vec<_> = case
        .assignments(&a)
        .await
        .into_iter()
        .map(|r| (r.id, r.outcome))
        .collect();
    assert_eq!(
        rows,
        vec![(a1, Some(DispatchedJobOutcome::Completed))],
        "after 5: dj(build:A)"
    );
    assert_eq!(
        case.attempts(A).await.first().map(|t| t.outcome),
        Some(AttemptOutcome::Substituted),
        "after 5: att(A)[0].outcome"
    );
    let phases: Vec<i16> = case.phases(a1).await.into_iter().map(|p| p.phase).collect();
    assert_eq!(
        phases,
        vec![
            JobPhase::SubstituteFetch.as_i16(),
            JobPhase::NarPush.as_i16()
        ],
        "after 5: dispatched_job_phase(a1)"
    );
    case.check("step 5").await;

    case.finish().await;
}

#[tokio::test]
async fn c26_a_builtin_fixed_output_derivation_is_a_download_job_for_any_architecture() {
    let case = SchedulerCase::start(
        shape()
            .one(EvaluationId::now_v7(), A, A_OUT)
            .system("builtin")
            .fixed_output(),
    )
    .await;
    case.connect(W1, w_all().arch(&[ARM])).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    case.check("step 1").await;

    let download = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 2: W1 gets build:A");
    assert_eq!(
        assigned_job_key_and_build_requirement(Some(&download)),
        Some((a.clone(), requirement("builtin", &[]))),
        "after 2: result.job_id and requirement"
    );
    let spec = build_spec(&download);
    assert_eq!(
        (spec.kind, spec.is_fixed_output),
        (BuildSpecKind::Download, true),
        "after 2: result.job kind and is_fixed_output"
    );
    let open = case
        .open_assignment(&a)
        .await
        .expect("after 2: open(build:A)");
    assert_eq!(open.worker_id, W1, "after 2: open(build:A).worker_id");
    case.check("step 2").await;

    case.finish().await;
}
#[tokio::test]
async fn c27_connecting_closes_all_open_worker_dispatches() {
    let case = SchedulerCase::start(
        shape()
            .one(EvaluationId::now_v7(), A, A_OUT)
            .open_assignment()
            .by_worker(W1)
            .dispatched_at(ago(3600))
            .startable(B, B_OUT)
            .open_assignment()
            .by_worker(W1)
            .dispatched_at(from_now(60)),
    )
    .await;
    case.connect(W2, w_all()).await;
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.connect(W1, w_all()).await;
    for (key, path) in [(&a, "A"), (&b, "B")] {
        let rows = case.assignments(key).await;
        let [row] = rows.as_slice() else {
            panic!("after 1: dj(build:{path}) has a single row, got {rows:?}");
        };
        assert_eq!(
            row.outcome,
            Some(DispatchedJobOutcome::Abandoned),
            "after 1: dj(build:{path}).outcome"
        );
        assert!(
            row.finished_at.is_some_and(is_recent),
            "after 1: dj(build:{path}).finished_at ~now"
        );
    }
    let connections = case.connections(W1).await;
    let [connection] = connections.as_slice() else {
        panic!("after 1: worker_connection(W1) has a single row, got {connections:?}");
    };
    assert!(
        is_recent(connection.connected_at),
        "after 1: worker_connection(W1).connected_at ~now"
    );
    assert_eq!(
        connection.disconnected_at, None,
        "after 1: worker_connection(W1).disconnected_at"
    );
    assert_eq!(
        (case.sb(A).await.status, case.sb(B).await.status),
        (BuildStatus::Queued, BuildStatus::Queued),
        "after 1: sb(A).status and sb(B).status"
    );
    assert_eq!(case.signals(W1), vec![], "after 1: signals(W1)");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn c28_registering_on_second_instance_closes_rows_on_first_and_requeues_build() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let second = case.second_instance().await;
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    let a1 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A")
        .assignment_id();
    case.check("step 1").await;
    second.check("step 1").await;

    second.connect(W1, w_all()).await;
    let rows: Vec<_> = case
        .assignments(&a)
        .await
        .into_iter()
        .map(|r| (r.id, r.outcome))
        .collect();
    assert_eq!(
        rows,
        vec![(a1, Some(DispatchedJobOutcome::Abandoned))],
        "after 2: dj(build:A)"
    );
    let open_connections: Vec<_> = case
        .connections(W1)
        .await
        .into_iter()
        .filter(|c| c.disconnected_at.is_none())
        .map(|c| c.server_instance)
        .collect();
    assert_eq!(
        open_connections,
        vec![Some(second.scheduler.db.server_instance_id)],
        "after 2: open worker_connection(W1)"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 2: sb(A).status"
    );
    second.check("step 2").await;

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn c29_a_passthrough_fetches_only_the_outputs_it_did_not_leave_out() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(X)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .entry_point(&attr_of(X))
            .job()
            .output(X_OUT)
            .depends_on_outputs(A, &["out"])
            .derivation(A)
            .inputs_recorded()
            .probed()
            .cache_available()
            .job()
            .output(A_OUT)
            .unneeded_output(A_DEV, "dev")
            .build_status(BuildStatus::Queued),
    )
    .await;
    case.connect(W1, w_all()).await;

    case.admit_startable_moves().await;
    let substitute = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A");
    let outputs: Vec<&str> = build_spec(&substitute)
        .outputs
        .iter()
        .map(|o| o.name.as_str())
        .collect();
    assert_eq!(outputs, vec!["out"], "after 1: result.job.outputs");
    case.check("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn c30_a_build_requires_only_the_outputs_its_derivation_names_of_an_input() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .startable(X, X_OUT)
            .depends_on_outputs(A, &["out"])
            .derivation(A)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .job()
            .output(A_OUT)
            .named_output(A_DEV, "dev")
            .build_status(BuildStatus::Completed)
            .cached_path(A_OUT, "a")
            .cached_path(A_DEV, "a-dev"),
    )
    .await;
    case.connect(W1, w_all()).await;

    case.admit_startable_moves().await;
    let build = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:X");
    assert_eq!(
        build.pending.direct_inputs(),
        [StorePathNode::without_references(
            decode_store_path_hash_into_two_u64_words(A_OUT),
            5
        )],
        "after 1: result.job.direct_inputs"
    );
    case.check("step 1").await;
    case.finish().await;
}

fn assigned_job_key_and_build_requirement(
    assignment: Option<&Assignment>,
) -> Option<(String, BuildRequirement)> {
    let assignment = assignment?;
    let Job::Compute(build) = &assignment.job else {
        return None;
    };
    Some((assignment.job_id().to_owned(), build.requirement.clone()))
}

fn requirement(architecture: &str, features: &[&str]) -> BuildRequirement {
    BuildRequirement {
        architecture: architecture.into(),
        required_features: features.iter().map(|f| (*f).into()).collect(),
    }
}

fn taken(assignment: Option<&Assignment>) -> Option<String> {
    assignment.map(|a| a.job_id().to_owned())
}

fn build_spec(assignment: &Assignment) -> &BuildSpec {
    let Job::Compute(build) = &assignment.job else {
        panic!("a build job, got {:?}", assignment.job);
    };
    &build.build
}

async fn open_rows(case: &SchedulerCase, keys: &[String]) -> Vec<(String, String)> {
    let mut open = Vec::new();
    for key in keys {
        if let Some(row) = case.open_assignment(key).await {
            open.push((key.clone(), row.worker_id));
        }
    }
    open
}

#[tokio::test]
async fn c31_a_restricted_worker_takes_only_substitutions_its_job_policy_allows() {
    let case = start_with_trusted_and_other_substitution().await;
    case.connect(RESTRICTED_WORKER, w_network_build()).await;
    assert_takes_only_trusted_substitution(&case, RESTRICTED_WORKER).await;
    case.finish().await;
}

#[tokio::test]
async fn a_worker_added_by_a_restricted_proxy_takes_only_substitutions_the_policy_allows() {
    let case = start_with_trusted_and_other_substitution().await;
    case.connect_proxy_session(RESTRICTED_WORKER).await;
    case.connect_added_worker(W1, RESTRICTED_WORKER, w_network_build())
        .await;
    assert_takes_only_trusted_substitution(&case, W1).await;
    case.finish().await;
}

async fn start_with_trusted_and_other_substitution() -> SchedulerCase {
    let e1 = EvaluationId::now_v7();
    let (trusted, other) = (CacheUpstreamId::now_v7(), CacheUpstreamId::now_v7());
    SchedulerCase::start_with_job_policy(
        shape()
            .passthrough(e1)
            .verified_by(other)
            .derivation(B)
            .inputs_recorded()
            .probed()
            .cache_available()
            .entry_point(&attr_of(B))
            .job()
            .output(B_OUT)
            .build_status(BuildStatus::Queued)
            .verified_by(trusted)
            .into_cache(CacheId::now_v7())
            .upstream(
                trusted,
                "https://trusted.invalid",
                TRUSTED_KEY,
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadWrite,
                true,
            )
            .upstream(
                other,
                "https://other.invalid",
                "other-1:o0o0",
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadWrite,
                true,
            ),
        Arc::new(TrustedSubstitutionsOnly),
    )
    .await
}

async fn assert_takes_only_trusted_substitution(case: &SchedulerCase, restricted: &str) {
    let (a, b) = (case.key(A).await, case.key(B).await);

    case.admit_startable_moves().await;
    let taken = case.request_job(restricted, JobKind::Build).await;
    assert_eq!(
        taken.map(|j| j.job_id().to_owned()),
        Some(b),
        "after 1: result.job_id"
    );
    case.check("step 1").await;

    case.idle(restricted, JobKind::Build).await;
    assert!(case.pending(&a).await, "after 2: pending(build:A)");
    case.check("step 2").await;

    case.connect(W2, w_network_build()).await;
    let taken = case.request_job(W2, JobKind::Build).await;
    assert_eq!(
        taken.map(|j| j.job_id().to_owned()),
        Some(a),
        "after 3: result.job_id"
    );
    case.check("step 3").await;
}

#[tokio::test]
async fn c32_a_reject_or_release_from_a_worker_that_does_not_run_the_job_keeps_the_job_running_on_its_real_worker()
 {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().one(e1, A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    let a = case.key(A).await;
    case.admit_startable_moves().await;
    case.request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A");
    case.check("step 1").await;

    case.scheduler.job_rejected(W2, &a, false).await;
    assert_eq!(
        case.active(&a).await.as_deref(),
        Some(W1),
        "after 2: active(build:A)"
    );
    assert!(!case.pending(&a).await, "after 2: pending(build:A)");
    case.check("step 2").await;

    case.scheduler.drop_assignment(W2, &a).await;
    assert_eq!(
        case.active(&a).await.as_deref(),
        Some(W1),
        "after 3: active(build:A)"
    );
    case.check("step 3").await;
    case.finish().await;
}

#[tokio::test]
async fn c33_a_capability_update_fills_a_worker_that_can_now_build() {
    let case =
        SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT).system(ARM)).await;
    case.connect(W1, w_all()).await;
    case.idle(W1, JobKind::Build).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    assert_eq!(
        case.job_limit(W1, JobKind::Build, 1).await.len(),
        0,
        "after 1: the x86 worker W1 cannot take the ARM build:A"
    );
    case.check("step 1").await;

    case.capabilities(W1, w_all().arch(&[X86, ARM])).await;
    let assignment = case.claim_waiting_assignments(W1).await;
    assert_eq!(
        taken(assignment.first()),
        Some(a),
        "after 2: W1 takes build:A"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn c34_a_reject_fills_the_other_worker_with_a_free_slot() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    case.request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A");
    assert_eq!(
        case.job_limit(W2, JobKind::Build, 1).await.len(),
        0,
        "after 1: nothing is left for W2"
    );
    case.check("step 1").await;

    case.reject(W1, &a).await;
    let assignment = case.claim_waiting_assignments(W2).await;
    assert_eq!(
        taken(assignment.first()),
        Some(a),
        "after 2: W2 takes build:A"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn c35_a_claim_lost_in_a_fill_drops_the_job() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    case.demote_path(A).await;
    assert!(case.pending(&a).await, "after 1: pending(build:A)");
    case.check("step 1").await;

    let lost = case.job_limit(W1, JobKind::Build, 1).await;
    assert_eq!(taken(lost.first()), None, "after 2: result == nothing");
    assert!(!case.pending(&a).await, "after 2: pending(build:A)");
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn c36_a_resync_skips_a_build_that_finished_after_its_scan() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    let scanned =
        gradient_db::graph::promotion::find_startable_shared_builds(&case.scheduler.db.worker_db)
            .await
            .expect("the startable scan runs");
    assert_eq!(scanned.len(), 1, "after 1: the scan reads sb(A)");
    case.check("step 1").await;

    let assignment = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 2: W1 gets build:A");
    case.report_building(W1, &a).await;
    case.commit_nar(output_nar(A, A_OUT)).await;
    case.complete(W1, &a, assignment.assignment_id(), Vec::new(), 5)
        .await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Completed,
        "after 2: sb(A).status"
    );
    case.check("step 2").await;

    crate::loops::admit_untracked_startable_builds(&case.scheduler, scanned)
        .await
        .expect("the resync admits");
    assert!(!case.pending(&a).await, "after 3: pending(build:A)");
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn c37_a_failed_claim_keeps_the_job_pending_until_the_next_fill() {
    let mut case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    case.check("step 1").await;

    case.graph_writer_down().await;
    let heartbeat_timeout = case.set_worker_heartbeat_timeout(2);
    let refused = case.request_job(W1, JobKind::Build).await;
    assert_eq!(taken(refused.as_ref()), None, "after 2: result == nothing");
    assert_eq!(
        case.claim_waiting_assignments(W1).await.len(),
        0,
        "after 2: a pick of the fill timer fails its claim too"
    );
    assert!(case.pending(&a).await, "after 2: pending(build:A)");
    case.set_worker_heartbeat_timeout(heartbeat_timeout);
    case.graph_writer_up().await;
    case.check("step 2").await;

    let assignment = case.job_limit(W1, JobKind::Build, 1).await;
    assert_eq!(
        taken(assignment.first()),
        Some(a),
        "after 3: the next fill hands build:A out again"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn c38_a_disconnect_fills_a_free_worker_with_the_returned_build() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    case.request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A");
    case.idle(W2, JobKind::Build).await;
    case.job_limit(W2, JobKind::Build, 1).await;
    case.check("step 1").await;

    case.disconnect(W1).await;
    let assignment = case.claim_waiting_assignments(W2).await;
    assert_eq!(
        taken(assignment.first()),
        Some(a),
        "after 2: W2 takes build:A"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn c39_an_unreclaimed_build_fills_a_free_worker_after_the_grace() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect_reclaiming(W1, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    case.request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A");
    case.report_building(W1, &a).await;
    case.disconnect(W1).await;
    case.connect(W2, w_all()).await;
    case.idle(W2, JobKind::Build).await;
    case.job_limit(W2, JobKind::Build, 1).await;
    case.check("step 1").await;

    case.requeue_unreclaimed_after(std::time::Duration::from_secs(600))
        .await;
    let assignment = case.claim_waiting_assignments(W2).await;
    assert_eq!(
        taken(assignment.first()),
        Some(a),
        "after 2: W2 takes build:A"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn c42_a_job_limit_that_arrives_before_the_final_report_gets_the_next_build_when_the_report_lands()
 {
    let case = SchedulerCase::start(shape().two(EvaluationId::now_v7())).await;
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;
    let b = case.key(B).await;

    case.admit_startable_moves().await;
    let first = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets a build");
    let (finished, finished_path, finished_out, next) = if first.job_id() == a {
        (a, A, A_OUT, b)
    } else {
        (b, B, B_OUT, a)
    };
    case.report_building(W1, &finished).await;
    case.check("step 1").await;

    let early = case.job_limit(W1, JobKind::Build, 2).await;
    assert_eq!(
        taken(early.first()),
        None,
        "after 2: W1 is at capacity while its report is in flight"
    );
    case.check("step 2").await;

    case.commit_nar(output_nar(finished_path, finished_out))
        .await;
    case.complete(W1, &finished, first.assignment_id(), Vec::new(), 5)
        .await;
    let assignment = case.claim_waiting_assignments(W1).await;
    assert_eq!(
        taken(assignment.first()),
        Some(next),
        "after 3: W1 takes the other build without a heartbeat"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn c40_a_claimed_build_carries_only_the_closure_rows_the_worker_lacks() {
    let seed = shape()
        .one(EvaluationId::now_v7(), A, A_OUT)
        .add_missing_cached_build_input(A, B, B_OUT)
        .references(&[(C_OUT, "c")])
        .cached_path(C_OUT, "c");
    let case = SchedulerCase::start(seed).await;
    case.connect(W1, w_all()).await;
    case.install_worker_local_store_bloom_filter(W1, &[C_OUT])
        .await;
    case.admit_startable_moves().await;

    let assignment = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("W1 gets the build of A");

    let hashes: Vec<&str> = assignment
        .input_closure_rows
        .iter()
        .map(|row| row.hash.as_str())
        .collect();
    assert!(hashes.contains(&B_OUT), "{hashes:?}");
    assert!(!hashes.contains(&C_OUT), "{hashes:?}");
    case.finish().await;
}

async fn drv_rows_of_a_claimed_build(load_graph: bool) -> BTreeSet<(String, String)> {
    let seed = shape()
        .one(EvaluationId::now_v7(), A, A_OUT)
        .add_missing_cached_build_input(A, B, B_OUT);
    let case = SchedulerCase::start(seed).await;
    let graph = &case.ctx.memory.derivation_dependencies;
    if load_graph {
        load_in_flight_evaluations(&case.db.connection(), graph)
            .await
            .expect("the running evaluation loads into memory");
    }
    let a = case.db.id_of(A).await;
    assert_eq!(graph.reachable_build_derivations(a).is_some(), load_graph);
    case.connect(W1, w_all()).await;
    case.admit_startable_moves().await;

    let assignment = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("W1 gets the build of A");

    let rows = assignment
        .input_closure_rows
        .iter()
        .filter(|row| row.derivation.is_some())
        .map(|row| (row.hash.clone(), row.name.clone()))
        .collect();
    case.finish().await;
    rows
}

#[tokio::test]
async fn a_build_claimed_before_the_graph_is_loaded_gets_the_closure_from_the_database() {
    let from_database = drv_rows_of_a_claimed_build(false).await;
    let from_memory = drv_rows_of_a_claimed_build(true).await;

    assert_eq!(from_database.len(), 1, "the .drv file of B");
    assert_eq!(from_database, from_memory);
}

#[tokio::test]
async fn a_build_whose_closure_read_fails_is_not_sent_and_is_claimed_again() {
    let seed = shape()
        .one(EvaluationId::now_v7(), A, A_OUT)
        .add_input_source_and_cache_path("/nix/store/pppppppppppppppppppppppppppppppp-src")
        .add_missing_cached_build_input(A, B, B_OUT);
    let case = SchedulerCase::start(seed).await;
    case.connect(W1, w_all()).await;
    case.admit_startable_moves().await;
    for statement in [
        "ALTER TABLE derivation_input_source RENAME TO input_source_hidden",
        "CREATE FUNCTION failing_store_path(text) RETURNS text LANGUAGE plpgsql IMMUTABLE AS \
         $$ BEGIN RAISE EXCEPTION 'injected closure read failure'; END $$",
        "CREATE VIEW derivation_input_source AS SELECT derivation, hash, \
         failing_store_path(store_path::text) AS store_path, created_at FROM input_source_hidden",
    ] {
        case.db.execute(statement).await;
    }

    let unsent = case.request_job(W1, JobKind::Build).await;

    for statement in [
        "DROP VIEW derivation_input_source",
        "ALTER TABLE input_source_hidden RENAME TO derivation_input_source",
    ] {
        case.db.execute(statement).await;
    }
    assert!(unsent.is_none());
    assert_eq!(case.sb(A).await.status, BuildStatus::Queued);
    assert_eq!(
        case.attempts(A).await.last().unwrap().outcome,
        AttemptOutcome::Aborted
    );
    case.admit_startable_moves().await;
    let again = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("W1 gets the build of A again");
    assert!(
        again
            .input_closure_rows
            .iter()
            .any(|row| row.derivation.is_some())
    );
    case.check("after the second claim").await;
    case.finish().await;
}

#[tokio::test]
async fn a_chain_link_assigned_at_its_inputs_build_output_carries_the_drv_file_of_its_input() {
    let chain = chain_with_b_building_on(W1, 2).await;
    let case = &chain.case;
    let b = case.db.id_of(B).await;

    report_b_output(&chain, W1).await;
    case.scheduler.counts().await.expect("the scheduler counts");
    let assigned = case.process_queued_dispatch(W1).await;

    let [a] = assigned.as_slice() else {
        panic!("W1 gets A only, got {}", assigned.len());
    };
    assert_eq!(a.job_id(), chain.a);
    let drv_rows: Vec<_> = a
        .input_closure_rows
        .iter()
        .filter_map(|row| row.derivation)
        .collect();
    assert_eq!(drv_rows, vec![b]);
    assert!(
        a.input_closure_rows.iter().all(|row| row.hash != B_OUT),
        "the uploading output of B is left out: {:?}",
        a.input_closure_rows
    );
    chain.case.finish().await;
}

#[tokio::test]
async fn a_chain_link_assigned_at_its_inputs_build_output_leaves_out_the_drv_files_on_the_worker() {
    let chain = chain_with_b_building_on(W1, 2).await;
    let case = &chain.case;
    let (b_drv_hash, _) = B
        .rsplit('/')
        .next()
        .and_then(|name| name.split_once('-'))
        .expect("a hash");
    case.install_worker_local_store_bloom_filter(W1, &[b_drv_hash])
        .await;

    report_b_output(&chain, W1).await;
    case.scheduler.counts().await.expect("the scheduler counts");
    let assigned = case.process_queued_dispatch(W1).await;

    let [a] = assigned.as_slice() else {
        panic!("W1 gets A only, got {}", assigned.len());
    };
    assert_eq!(a.job_id(), chain.a);
    assert!(
        a.input_closure_rows
            .iter()
            .all(|row| row.derivation.is_none()),
        "{:?}",
        a.input_closure_rows
    );
    chain.case.finish().await;
}

#[tokio::test]
async fn a_chain_link_whose_closure_read_fails_is_withdrawn_and_assigned_after_the_commit() {
    let chain = chain_with_b_building_on(W1, 2).await;
    let case = &chain.case;
    report_b_output(&chain, W1).await;
    case.scheduler.counts().await.expect("the scheduler counts");
    case.db
        .execute("ALTER TABLE derivation_input_source RENAME TO input_source_hidden")
        .await;

    let unsent = case.process_queued_dispatch(W1).await;

    case.db
        .execute("ALTER TABLE input_source_hidden RENAME TO derivation_input_source")
        .await;
    assert!(unsent.is_empty(), "{}", unsent.len());
    assert_eq!(
        case.scheduler
            .counts()
            .await
            .expect("the scheduler counts")
            .active,
        1,
        "only B is left on W1"
    );
    complete_input_build(&chain, W1).await;
    case.admit_startable_moves().await;
    let again = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("W1 gets the build of A after the commit of B");
    assert_eq!(again.job_id(), chain.a);
    case.check("after the commit of B").await;
    chain.case.finish().await;
}

#[tokio::test]
async fn c41_a_resync_admits_untracked_builds_without_waking_the_kick_pass() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let build_kick = case.scheduler.build_kick.clone();
    case.ctx
        .memory
        .startable_set
        .on_move(move || build_kick.kick());
    let kicks = || {
        case.scheduler
            .build_kick
            .generation
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    let a = case.key(A).await;

    let before = kicks();
    case.resync_startable_set().await;
    assert!(case.pending(&a).await, "after 1: pending(build:A)");
    assert_eq!(kicks(), before, "after 1: kicks");
    case.check("step 1").await;

    case.resync_startable_set().await;
    assert!(case.pending(&a).await, "after 2: pending(build:A)");
    assert_eq!(kicks(), before, "after 2: kicks");
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn c43_a_rejected_build_is_not_offered_back_to_the_rejecting_worker() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    case.connect(W2, w_all()).await;
    let a = case.key(A).await;

    case.admit_startable_moves().await;
    case.request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets build:A");
    case.reject(W1, &a).await;
    case.check("step 1").await;

    let again = case.request_job(W1, JobKind::Build).await;
    assert_eq!(taken(again.as_ref()), None, "after 2: W1 gets nothing");
    assert!(case.pending(&a).await, "after 2: pending(build:A)");
    case.check("step 2").await;

    let other = case.request_job(W2, JobKind::Build).await;
    assert_eq!(taken(other.as_ref()), Some(a), "after 3: W2 gets build:A");
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn c44_a_fleet_drain_refuses_claims_of_an_instance_with_a_stale_cache_and_outlives_a_restart()
{
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    let second = case.second_instance().await;
    second.connect(W2, w_all()).await;
    let a = case.key(A).await;

    second.resync_startable_set().await;
    assert!(second.pending(&a).await, "after 1: I2.pending(build:A)");
    second.check("step 1").await;

    case.drain_server(true).await;
    assert!(
        !second.scheduler.draining.is_draining().await,
        "after 2: I2 still caches no drain"
    );

    let refused = second.request_job(W2, JobKind::Build).await;
    assert!(refused.is_none(), "after 3: result == nothing");
    assert_eq!(case.assignments(&a).await, vec![], "after 3: dj(build:A)");
    second.check("step 3").await;

    second.restart_server().await;
    assert!(
        second.scheduler.draining.is_draining().await,
        "after 4: I2 reads the drain at start"
    );
    second.check("step 4").await;

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn c45_a_claim_whose_build_start_fails_counts_as_an_abandoned_claim() {
    let case = SchedulerCase::start(shape().one(EvaluationId::now_v7(), A, A_OUT)).await;
    case.connect(W1, w_all()).await;
    let a = case.key(A).await;
    case.admit_startable_moves().await;
    assert!(case.pending(&a).await, "after 1: pending(build:A)");

    let db = case.db.connection();
    db.execute_unprepared(
        "CREATE FUNCTION refuse_build_start() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused'; END $$; \
         CREATE TRIGGER refuse_build_start BEFORE UPDATE ON derivation_build \
         FOR EACH ROW EXECUTE FUNCTION refuse_build_start();",
    )
    .await
    .expect("the trigger installs");

    assert!(
        case.request_job(W1, JobKind::Build).await.is_none(),
        "after 2: result == nothing"
    );
    let count = |label| {
        count_of(
            case.scheduler.minute_stats,
            metric::ABANDONED_DISPATCH_CLAIMS,
            label,
        )
    };
    assert_eq!(count("error"), 1, "after 2: abandoned claims (error)");
    assert_eq!(count("aborted"), 0, "after 2: abandoned claims (aborted)");

    db.execute_unprepared("DROP TRIGGER refuse_build_start ON derivation_build;")
        .await
        .expect("the trigger drops");
    case.finish().await;
}

#[tokio::test]
async fn c_fill_a_job_limit_hands_out_claimed_assignments() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().two(e1)).await;
    case.connect(W1, w_all().slots(2)).await;
    let (a, b) = (case.key(A).await, case.key(B).await);
    case.admit_startable_moves().await;

    let claimed = case.job_limit(W1, JobKind::Build, 2).await;

    let mut claimed_keys: Vec<String> = claimed.iter().map(|c| c.job_id().to_owned()).collect();
    claimed_keys.sort_unstable();
    let mut expected = vec![a.clone(), b.clone()];
    expected.sort_unstable();
    assert_eq!(claimed_keys, expected, "both builds are claimed");
    assert_eq!(
        open_rows(&case, &[a.clone(), b.clone()]).await,
        vec![(a.clone(), W1.into()), (b.clone(), W1.into())],
        "each build has one open row on W1"
    );
    assert_eq!(case.assignments(&a).await.len(), 1, "one row for build:A");
    assert_eq!(case.assignments(&b).await.len(), 1, "one row for build:B");
    case.check("after the fill").await;
    case.finish().await;
}

#[tokio::test]
async fn c_fill_a_lost_claim_returns_the_job_and_the_next_fill_assigns_the_other() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .one(e1, A, A_OUT)
            .startable(B, B_OUT)
            .add_missing_cached_build_input(B, X, X_OUT),
    )
    .await;
    let second = case.second_instance().await;
    case.connect(W1, w_all().slots(2)).await;
    second.connect(W2, w_all()).await;
    let (a, b) = (case.key(A).await, case.key(B).await);
    case.admit_startable_moves().await;
    second.resync_startable_set().await;

    let taken_by_second = second.request_job(W2, JobKind::Build).await;
    assert_eq!(
        taken(taken_by_second.as_ref()),
        Some(a.clone()),
        "the second instance claims the better scored build:A"
    );

    case.scheduler.update_job_limit(W1, JobKind::Build, 2).await;
    case.scheduler.counts().await.expect("the scheduler counts");
    let picked = case.drain_picked_assignments(W1);
    let mut picked_keys: Vec<String> = picked.iter().map(|p| p.job_id().to_owned()).collect();
    picked_keys.sort();
    let mut both = vec![a.clone(), b.clone()];
    both.sort();
    assert_eq!(
        picked_keys, both,
        "the fill picks build:A and build:B for W1"
    );

    let claimed = case.claim_picked_assignments(W1, picked).await;
    assert_eq!(
        claimed
            .iter()
            .map(|c| c.job_id().to_owned())
            .collect::<Vec<_>>(),
        vec![b.clone()],
        "the claim of build:A is lost, only build:B is claimed on W1"
    );
    assert_eq!(
        case.claim_waiting_assignments(W1).await.len(),
        0,
        "the fill after the lost claim has nothing left for W1"
    );
    assert_eq!(
        open_rows(&case, &[a.clone(), b.clone()]).await,
        vec![(a.clone(), W2.into()), (b.clone(), W1.into())],
        "build:A stays on W2"
    );
    assert!(!case.pending(&a).await, "the lost build:A leaves pending");
    case.check("after the fill").await;
    second.check("after the fill").await;
    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn c_fill_a_completion_arriving_during_a_claim_batch_refills_the_slot() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().two(e1).startable(C, C_OUT)).await;
    case.connect(W1, w_all().slots(2)).await;
    let keys = [case.key(A).await, case.key(B).await, case.key(C).await];
    case.admit_startable_moves().await;

    let running = case.job_limit(W1, JobKind::Build, 1).await;
    let [running] = running.as_slice() else {
        panic!("one build runs, got {}", running.len());
    };
    case.report_building(W1, running.job_id()).await;
    case.scheduler.update_job_limit(W1, JobKind::Build, 2).await;
    case.scheduler.counts().await.expect("the scheduler counts");
    let mut picked = case.drain_picked_assignments(W1);
    assert_eq!(picked.len(), 1, "the second slot picks one build");

    case.scheduler
        .release_worker_slot(W1, running.job_id(), running.assignment_id(), true)
        .await;
    case.scheduler.counts().await.expect("the scheduler counts");
    picked.extend(case.drain_picked_assignments(W1));
    assert_eq!(picked.len(), 2, "the freed slot picks the third build");

    let mut claimed: Vec<String> = case
        .claim_picked_assignments(W1, picked)
        .await
        .iter()
        .map(|c| c.job_id().to_owned())
        .collect();
    claimed.sort_unstable();
    let mut waiting: Vec<String> = keys
        .into_iter()
        .filter(|key| key != running.job_id())
        .collect();
    waiting.sort_unstable();
    assert_eq!(claimed, waiting, "both picked builds are claimed");
    case.complete(W1, running.job_id(), running.assignment_id(), Vec::new(), 5)
        .await;
    case.check("after the completion").await;
    case.finish().await;
}

struct UploadingChain {
    case: SchedulerCase,
    evaluation: EvaluationId,
    a: String,
    b: String,
    b_assignment: gradient_entity::ids::DispatchedJobId,
}

async fn chain_with_b_building_on(builder: &str, slots: u32) -> UploadingChain {
    let evaluation = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().chain(evaluation)).await;
    case.connect(builder, w_all().slots(slots)).await;
    start_b_building_on_worker(case, evaluation, builder, slots).await
}

async fn two_build_chain_on_protocol_version(
    builder: &str,
    slots: u32,
    protocol_version: u16,
) -> UploadingChain {
    let evaluation = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().chain(evaluation)).await;
    case.connect_old_protocol(builder, w_all().slots(slots), protocol_version)
        .await;
    start_b_building_on_worker(case, evaluation, builder, slots).await
}

async fn chain_with_b_building_on_worker_with_three_core_snapshot(builder: &str) -> UploadingChain {
    chain_with_b_building_with_three_core_snapshot(builder, 2).await
}

async fn chain_with_b_building_with_three_core_snapshot(
    builder: &str,
    slots: u32,
) -> UploadingChain {
    three_core_chain_on_protocol_version(builder, slots, *gradient_wire::PROTO_VERSIONS.end()).await
}

async fn three_core_chain_on_protocol_version(
    builder: &str,
    slots: u32,
    protocol_version: u16,
) -> UploadingChain {
    let evaluation = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().chain(evaluation)).await;
    send_three_core_averages(&case).await;
    case.connect_old_protocol(builder, w_all().slots(slots).cpus(8), protocol_version)
        .await;
    start_b_building_on_worker(case, evaluation, builder, slots).await
}

pub(super) async fn send_three_core_averages(case: &SchedulerCase) {
    let instance = Arc::new(three_core_fleet_average_context());
    case.scheduler.scoring.instance.store(Arc::clone(&instance));
    case.scheduler
        .cast(crate::actor::SchedulerMsg::UpdateInstanceContext(instance))
        .await
        .expect("the instance context reaches the scheduler");
}

fn three_core_fleet_average_context() -> gradient_pool::score::InstanceContext {
    let over_a_day = |mean| gradient_pool::score::Windowed {
        w24h: Some(mean),
        ..gradient_pool::score::Windowed::default()
    };
    gradient_pool::score::InstanceContext {
        cpu_time_ms: over_a_day(90_000.0),
        build_time_ms: over_a_day(30_000.0),
        ..gradient_pool::score::InstanceContext::default()
    }
}

async fn start_b_building_on_worker(
    case: SchedulerCase,
    evaluation: EvaluationId,
    builder: &str,
    slots: u32,
) -> UploadingChain {
    let (a, b) = (case.key(A).await, case.key(B).await);
    case.admit_startable_moves().await;
    let claimed = case.job_limit(builder, JobKind::Build, slots).await;
    assert_eq!(
        taken(claimed.first()),
        Some(b.clone()),
        "{builder} builds B"
    );
    case.report_building(builder, &b).await;
    UploadingChain {
        b_assignment: claimed[0].assignment_id(),
        case,
        evaluation,
        a,
        b,
    }
}

async fn complete_input_build(chain: &UploadingChain, builder: &str) {
    chain.case.commit_nar(output_nar(B, B_OUT)).await;
    chain
        .case
        .complete(builder, &chain.b, chain.b_assignment, Vec::new(), 5)
        .await;
}

async fn report_b_output(chain: &UploadingChain, builder: &str) {
    chain
        .case
        .report_build_output(builder, &chain.b, vec![build_output(B, B_OUT)], false, None)
        .await;
}

#[tokio::test]
async fn c46_a_chain_link_is_assigned_in_memory_at_its_inputs_build_output() {
    for (protocol_version, waits) in [(79, true), (80, false)] {
        chain_link_is_assigned_in_memory(protocol_version, waits).await;
    }
}

async fn chain_link_is_assigned_in_memory(protocol_version: u16, waits: bool) {
    let chain = two_build_chain_on_protocol_version(W1, 2, protocol_version).await;
    let case = &chain.case;

    report_b_output(&chain, W1).await;

    let assign = case.last_assign_job(W1).await;
    assert_eq!(assign.job_id, chain.a);
    assert_eq!(
        assign.uncommitted_input_paths,
        vec![build_output(B, B_OUT).store_path]
    );
    assert_eq!(case.sb(A).await.status, BuildStatus::Created);
    assert_eq!(case.sb(A).await.attempt, 0);
    assert_eq!(case.dispatched_jobs_of(A).await, vec![]);
    assert_eq!(
        case.job_waits_for_input_commit(W1, &chain.a).await,
        Some(waits)
    );
    assert_eq!(case.job_demand(W1, JobKind::Build), 0);
    case.check("after the build output").await;
    chain.case.finish().await;
}

#[tokio::test]
async fn c47_a_parent_queued_by_the_same_report_gets_no_assignment_in_memory() {
    let chain = chain_with_b_building_on(W1, 2).await;
    let case = &chain.case;
    case.commit_nar(output_nar(B, B_OUT)).await;

    report_b_output(&chain, W1).await;

    assert_eq!(case.sb(A).await.status, BuildStatus::Queued);
    case.wait_for_scheduler().await;
    assert_eq!(taken(case.drain_picked_assignments(W1).first()), None);
    assert_eq!(case.job_waits_for_input_commit(W1, &chain.a).await, None);
    case.admit_startable_moves().await;
    assert!(case.tracked(&chain.a).await, "A queues normally");
    chain.case.finish().await;
}

#[tokio::test]
async fn c48_it_prefers_the_worker_that_built_the_input() {
    let chain = chain_with_b_building_on(W2, 2).await;
    let case = &chain.case;
    case.connect(W1, w_all().slots(2)).await;
    case.install_worker_local_store_bloom_filter(W1, &[B_OUT])
        .await;
    assert!(case.job_limit(W1, JobKind::Build, 2).await.is_empty());

    report_b_output(&chain, W2).await;

    assert_eq!(case.last_assign_job(W2).await.job_id, chain.a);
    assert_eq!(taken(case.drain_picked_assignments(W1).first()), None);
    assert_eq!(case.job_waits_for_input_commit(W1, &chain.a).await, None);
    chain.case.finish().await;
}

#[tokio::test]
async fn c49_an_input_failing_or_requeued_cancels_it_and_frees_the_slot() {
    let chain = chain_with_b_building_on(W1, 2).await;
    let case = &chain.case;
    report_b_output(&chain, W1).await;
    assert_eq!(case.last_assign_job(W1).await.job_id, chain.a);

    case.fail(
        W1,
        &chain.b,
        chain.b_assignment,
        failure(BuildFailureKind::Transient),
    )
    .await;

    assert_eq!(case.last_abort_job(W1).await, Some(chain.a.clone()));
    assert_eq!(case.job_waits_for_input_commit(W1, &chain.a).await, None);
    assert_eq!(case.sb(A).await.status, BuildStatus::Created);
    case.check("after the failure").await;
    chain.case.finish().await;
}

#[tokio::test]
async fn c50_the_abort_of_a_still_queued_waiting_assignment_follows_it() {
    let chain = chain_with_b_building_on(W1, 2).await;
    let case = &chain.case;
    report_b_output(&chain, W1).await;

    case.fail(
        W1,
        &chain.b,
        chain.b_assignment,
        failure(BuildFailureKind::Transient),
    )
    .await;
    case.wait_for_scheduler().await;

    assert_eq!(
        case.sent_to(W1).aborts(),
        Vec::<String>::new(),
        "no AbortJob of A can overtake its queued AssignJob"
    );
    let queued = case.take_queued_scheduler_messages(W1);
    assert!(
        matches!(
            queued.as_slice(),
            [
                AssignmentMessage::JobAssignment(assignment),
                AssignmentMessage::CancelAssignmentAwaitingUpload { job_id, .. },
            ] if assignment.job_id() == chain.a && *job_id == chain.a
        ),
        "the cancel of A follows its assignment on the same channel"
    );
    chain.case.finish().await;
}

#[tokio::test]
async fn c51_an_input_returned_to_the_queue_cancels_it_and_frees_the_slot() {
    let chain = chain_with_b_building_on(W1, 2).await;
    let case = &chain.case;
    report_b_output(&chain, W1).await;
    assert_eq!(case.last_assign_job(W1).await.job_id, chain.a);

    case.replace_authorization(W1, ProjectAccess::no_project_access(), w_all().caps)
        .await;

    assert_eq!(case.sent_to(W1).aborts(), vec![chain.b.clone()]);
    assert_eq!(case.last_abort_job(W1).await, Some(chain.a.clone()));
    assert_eq!(case.job_waits_for_input_commit(W1, &chain.a).await, None);
    assert!(case.pending(&chain.b).await, "B returns to the queue");
    assert_eq!(case.sb(A).await.status, BuildStatus::Created);
    chain.case.finish().await;
}

#[tokio::test]
async fn c52_losing_the_inputs_worker_cancels_it_on_the_other_worker() {
    for protocol_version in [79, 80] {
        let chain = chain_with_a_waiting_on_the_other_worker(protocol_version).await;
        let case = &chain.case;

        case.disconnect(W1).await;

        assert_eq!(case.last_abort_job(W2).await, Some(chain.a.clone()));
        assert_eq!(case.job_waits_for_input_commit(W2, &chain.a).await, None);
        assert_eq!(case.sb(A).await.status, BuildStatus::Created);
        chain.case.finish().await;
    }
}

async fn chain_with_a_waiting_on_the_other_worker(protocol_version: u16) -> UploadingChain {
    let chain = two_build_chain_on_protocol_version(W1, 1, protocol_version).await;
    let case = &chain.case;
    case.connect(W2, w_all().slots(2)).await;
    assert!(case.job_limit(W2, JobKind::Build, 2).await.is_empty());
    if protocol_version == 80 {
        case.draining(W1).await;
    }
    report_b_output(&chain, W1).await;
    assert_eq!(case.last_assign_job(W2).await.job_id, chain.a);
    assert_eq!(case.job_waits_for_input_commit(W1, &chain.a).await, None);
    assert_eq!(
        case.job_waits_for_input_commit(W2, &chain.a).await,
        Some(true)
    );
    chain
}

#[tokio::test]
async fn the_resync_withdraws_a_waiting_build_that_can_no_longer_start() {
    for (derivation, status, protocol_version) in [
        (A, BuildStatus::Skipped, 79),
        (B, BuildStatus::DependencyFailed, 79),
        (A, BuildStatus::Skipped, 80),
        (B, BuildStatus::DependencyFailed, 80),
    ] {
        let chain = two_build_chain_on_protocol_version(W1, 2, protocol_version).await;
        let case = &chain.case;
        report_b_output(&chain, W1).await;
        assert_eq!(case.last_assign_job(W1).await.job_id, chain.a);

        crate::loops::withdraw_early_assignments(&case.scheduler)
            .await
            .expect("the check of the waiting builds succeeds");
        assert_eq!(
            case.job_waits_for_input_commit(W1, &chain.a).await,
            Some(protocol_version == 79),
            "A stays on W1 while B is building"
        );

        let build = case.sb(derivation).await;
        let store_status = async |from: &'static [BuildStatus], to: BuildStatus| {
            build_change(gradient_entity::transition::Transition { from, to })
                .filter(CDerivationBuild::Id.eq(build.id))
                .exec(&case.scheduler.db.worker_db)
                .await
                .expect("the status changes without a message to the scheduler");
        };
        store_status(&[BuildStatus::Created, BuildStatus::Building], status).await;
        crate::loops::withdraw_early_assignments(&case.scheduler)
            .await
            .expect("the check of the waiting builds succeeds");

        assert_eq!(case.last_abort_job(W1).await, Some(chain.a.clone()));
        assert_eq!(case.job_waits_for_input_commit(W1, &chain.a).await, None);
        store_status(
            &[BuildStatus::Skipped, BuildStatus::DependencyFailed],
            build.status,
        )
        .await;
        chain.case.finish().await;
    }
}

#[tokio::test]
async fn c53_aborting_the_dependent_or_ending_the_session_cancels_it() {
    let aborted = chain_with_b_building_on(W1, 2).await;
    report_b_output(&aborted, W1).await;
    assert_eq!(aborted.case.last_assign_job(W1).await.job_id, aborted.a);

    aborted
        .case
        .abort_build(aborted.evaluation, A)
        .await
        .expect("the abort of A is accepted");

    assert_eq!(
        aborted.case.last_abort_job(W1).await,
        Some(aborted.a.clone())
    );
    assert_eq!(
        aborted
            .case
            .job_waits_for_input_commit(W1, &aborted.a)
            .await,
        None
    );
    aborted.case.check("after the abort").await;
    aborted.case.finish().await;

    let ended = chain_with_b_building_on(W1, 2).await;
    let case = &ended.case;
    report_b_output(&ended, W1).await;
    assert_eq!(case.last_assign_job(W1).await.job_id, ended.a);

    case.disconnect(W1).await;

    assert_eq!(case.last_abort_job(W1).await, None);
    case.connect(W2, w_all().slots(2)).await;
    case.admit_startable_moves().await;
    let claimed = case.job_limit(W2, JobKind::Build, 2).await;
    assert_eq!(taken(claimed.first()), Some(ended.b.clone()), "W2 builds B");
    case.report_building(W2, &ended.b).await;
    report_b_output(&ended, W2).await;
    assert_eq!(
        case.last_assign_job(W2).await.job_id,
        ended.a,
        "the ended session left no assignment of A behind"
    );
    ended.case.finish().await;
}

#[tokio::test]
async fn c54_the_waiting_job_builds_only_after_inputs_committed() {
    let chain = chain_with_b_building_on_worker_with_three_core_snapshot(W1).await;
    let case = &chain.case;
    report_b_output(&chain, W1).await;
    let waiting = case.last_assign_job(W1).await;
    assert_eq!(waiting.job_id, chain.a);

    complete_input_build(&chain, W1).await;
    assert_eq!(case.sb(A).await.status, BuildStatus::Queued);
    case.admit_startable_moves().await;

    let committed = case
        .last_inputs_committed(W1)
        .await
        .expect("W1 receives InputsCommitted for A");
    assert_eq!(committed.job_id, chain.a);
    assert_eq!(committed.paths, vec![build_output(B, B_OUT).store_path]);
    let dispatched: Vec<_> = case
        .dispatched_jobs_of(A)
        .await
        .iter()
        .map(|row| row.id)
        .collect();
    assert_eq!(dispatched, vec![waiting.assignment_id]);
    assert!(case.sb(A).await.ready_at.is_some());
    assert_eq!(case.pool_reserved_cores(W1).await, 3);
    assert_eq!(
        case.job_waits_for_input_commit(W1, &chain.a).await,
        Some(false)
    );
    case.check("after the commit").await;

    case.resync_startable_set().await;
    case.admit_startable_moves().await;
    assert_eq!(
        taken(case.claim_waiting_assignments(W1).await.first()),
        None,
        "the normal queue does not claim A a second time"
    );
    assert_eq!(case.dispatched_jobs_of(A).await.len(), 1);
    assert!(
        case.scheduler
            .owns_dispatch(W1, &chain.a, waiting.assignment_id)
            .await
            .unwrap()
    );
    chain.case.finish().await;
}

#[tokio::test]
async fn c55_a_promote_from_another_path_still_starts_it() {
    let chain = chain_with_b_building_on_worker_with_three_core_snapshot(W1).await;
    let case = &chain.case;
    report_b_output(&chain, W1).await;
    let waiting = case.last_assign_job(W1).await;

    case.commit_nar(output_nar(B, B_OUT)).await;
    assert_eq!(case.sb(A).await.status, BuildStatus::Queued);
    case.admit_startable_moves().await;

    let committed = case
        .last_inputs_committed(W1)
        .await
        .expect("W1 receives InputsCommitted for A");
    assert_eq!(committed.job_id, chain.a);
    assert_eq!(committed.paths, vec![build_output(B, B_OUT).store_path]);
    let dispatched: Vec<_> = case
        .dispatched_jobs_of(A)
        .await
        .iter()
        .map(|row| row.id)
        .collect();
    assert_eq!(dispatched, vec![waiting.assignment_id]);
    assert!(case.sb(A).await.ready_at.is_some());
    assert_eq!(
        case.pool_reserved_cores(W1).await,
        3,
        "B uploads and only A reserves cores"
    );
    case.check("after the commit").await;
    chain.case.finish().await;
}

#[tokio::test]
async fn c56_a_commit_without_core_headroom_cancels_it_and_queues_the_build() {
    let chain = three_core_chain_on_protocol_version(W1, 2, 79).await;
    let case = &chain.case;
    report_b_output(&chain, W1).await;
    assert_eq!(case.last_assign_job(W1).await.job_id, chain.a);

    case.fill_cores(W1).await;
    complete_input_build(&chain, W1).await;
    case.admit_startable_moves().await;

    assert_eq!(
        case.last_abort_job_with_reason(W1).await,
        Some((chain.a.clone(), INSUFFICIENT_CAPACITY_REASON.to_owned()))
    );
    assert!(case.last_inputs_committed(W1).await.is_none());
    assert!(case.pending(&chain.a).await, "A waits in the normal queue");
    assert_eq!(case.job_waits_for_input_commit(W1, &chain.a).await, None);
    assert_eq!(case.dispatched_jobs_of(A).await, vec![]);
    case.check("after the cancel").await;
    chain.case.finish().await;
}

#[tokio::test]
async fn c65_an_upload_assigns_no_job_to_a_worker_without_free_cores() {
    let chain = chain_with_b_building_with_three_core_snapshot(W1, 3).await;
    let case = &chain.case;
    case.fill_cores(W1).await;
    report_b_output(&chain, W1).await;

    assert!(case.process_queued_dispatch(W1).await.is_empty());
    assert_eq!(case.job_waits_for_input_commit(W1, &chain.a).await, None);

    complete_input_build(&chain, W1).await;
    case.admit_startable_moves().await;
    assert!(case.pending(&chain.a).await, "A waits in the normal queue");
    case.check("after the commit").await;
    chain.case.finish().await;
}

#[tokio::test]
async fn c66_commit_succeeds_when_other_work_cannot_take_reserved_cores() {
    let chain = chain_with_b_building_on_worker_with_three_core_snapshot(W1).await;
    let case = &chain.case;
    report_b_output(&chain, W1).await;
    assert_eq!(case.last_assign_job(W1).await.job_id, chain.a);
    assert_eq!(
        case.pool_reserved_cores(W1).await,
        3,
        "B uploads and only A reserves cores"
    );

    complete_input_build(&chain, W1).await;
    case.admit_startable_moves().await;

    assert_eq!(case.last_abort_job_with_reason(W1).await, None);
    assert_eq!(
        case.last_inputs_committed(W1)
            .await
            .map(|committed| committed.job_id),
        Some(chain.a.clone())
    );
    assert_eq!(case.pool_reserved_cores(W1).await, 3);
    case.check("after the commit").await;
    chain.case.finish().await;
}

#[tokio::test]
async fn c57_a_lost_inputs_committed_is_requeued_after_reconnect() {
    let chain = chain_with_b_building_on_worker_with_three_core_snapshot(W1).await;
    let case = &chain.case;
    report_b_output(&chain, W1).await;
    assert_eq!(case.last_assign_job(W1).await.job_id, chain.a);

    case.drop_next_inputs_committed(W1);
    complete_input_build(&chain, W1).await;
    case.admit_startable_moves().await;
    assert!(case.last_inputs_committed(W1).await.is_none());
    assert_eq!(case.dispatched_jobs_of(A).await.len(), 1);

    case.disconnect(W1).await;
    case.connect_reclaiming(W1, w_all().slots(2).cpus(8)).await;
    case.reclaim(W1, &[]).await;

    assert_eq!(case.sb(A).await.status, BuildStatus::Queued);
    case.check("after the reconnect").await;
    chain.case.finish().await;
}

#[tokio::test]
async fn c58_a_worker_that_lost_access_gets_its_waiting_job_withdrawn_at_once() {
    for protocol_version in [79, 80] {
        lost_access_withdraws_the_waiting_job(protocol_version).await;
    }
}

async fn lost_access_withdraws_the_waiting_job(protocol_version: u16) {
    let chain = chain_with_a_waiting_on_the_other_worker(protocol_version).await;
    let case = &chain.case;

    case.replace_authorization(W2, ProjectAccess::no_project_access(), w_all().caps)
        .await;

    assert_eq!(
        case.last_abort_job_with_reason(W2).await,
        Some((chain.a.clone(), "project deactivated worker".to_owned()))
    );
    assert_eq!(case.job_waits_for_input_commit(W2, &chain.a).await, None);

    complete_input_build(&chain, W1).await;
    case.admit_startable_moves().await;
    assert!(case.last_inputs_committed(W2).await.is_none());
    assert!(case.tracked(&chain.a).await, "A queues normally");
    case.check("after the withdrawal").await;
    chain.case.finish().await;
}

#[tokio::test]
async fn c59_a_build_aborted_before_the_claim_withdraws_the_waiting_job() {
    let chain = chain_with_b_building_on_worker_with_three_core_snapshot(W1).await;
    let case = &chain.case;
    report_b_output(&chain, W1).await;
    assert_eq!(case.last_assign_job(W1).await.job_id, chain.a);
    complete_input_build(&chain, W1).await;
    case.admit_startable_moves().await;

    case.transition(Transition::AbortBuild {
        evaluation: chain.evaluation,
        shared_build: case.sb(A).await.id,
    })
    .await;
    assert!(
        case.tracked(&chain.a).await,
        "the abort transition alone leaves A on W1"
    );
    assert_eq!(case.pool_reserved_cores(W1).await, 3);

    assert!(case.last_inputs_committed(W1).await.is_none());
    assert_eq!(case.last_abort_job(W1).await, Some(chain.a.clone()));
    assert_eq!(case.job_waits_for_input_commit(W1, &chain.a).await, None);
    assert!(
        !case.tracked(&chain.a).await,
        "the aborted A leaves the scheduler"
    );
    assert_eq!(case.pool_reserved_cores(W1).await, 0);
    case.check("after the abort").await;
    chain.case.finish().await;
}

async fn chain_with_a_committed_on(builder: &str) -> (UploadingChain, AssignJob) {
    let chain = chain_with_b_building_on_worker_with_three_core_snapshot(builder).await;
    report_b_output(&chain, builder).await;
    let waiting = chain.case.last_assign_job(builder).await;
    assert_eq!(waiting.job_id, chain.a);
    complete_input_build(&chain, builder).await;
    chain.case.admit_startable_moves().await;
    (chain, waiting)
}

async fn assert_withdrawn_from(case: &SchedulerCase, worker: &str, job_id: &str) {
    assert!(case.last_inputs_committed(worker).await.is_none());
    assert_eq!(case.last_abort_job(worker).await, Some(job_id.to_owned()));
    assert_eq!(case.job_waits_for_input_commit(worker, job_id).await, None);
    assert!(
        !case.tracked(job_id).await,
        "{worker} no longer holds {job_id}"
    );
    assert_eq!(case.pool_reserved_cores(worker).await, 0);
}

async fn assert_normal_queue_hands_out(
    case: &SchedulerCase,
    worker: &str,
    job_id: &str,
    waiting: &AssignJob,
) {
    let claimed = case.claim_waiting_assignments(worker).await;
    let [claimed] = claimed.as_slice() else {
        panic!("{worker} claims one build, got {}", claimed.len());
    };
    assert_eq!(claimed.job_id(), job_id);
    assert_ne!(claimed.assignment_id(), waiting.assignment_id);
    assert!(matches!(
        claimed.assignment_kind,
        DispatchAction::ClaimAndAssign
    ));
}

#[tokio::test]
async fn c60_a_claim_lost_to_another_instance_withdraws_the_waiting_job_and_queues_it_again() {
    let (chain, waiting) = chain_with_a_committed_on(W1).await;
    let case = &chain.case;
    let second = case.second_instance().await;
    second.connect(W2, w_all()).await;
    second.resync_startable_set().await;
    assert_eq!(
        taken(second.request_job(W2, JobKind::Build).await.as_ref()),
        Some(chain.a.clone()),
        "the second instance claims A before W1's claim runs"
    );

    assert_withdrawn_from(case, W1, &chain.a).await;

    second.reject(W2, &chain.a).await;
    case.admit_startable_moves().await;
    assert_normal_queue_hands_out(case, W1, &chain.a, &waiting).await;
    case.check("after the requeue").await;
    second.finish().await;
    chain.case.finish().await;
}

#[tokio::test]
async fn c61_a_failed_claim_withdraws_the_waiting_job_and_queues_it_again() {
    let (chain, waiting) = chain_with_a_committed_on(W1).await;
    let case = &chain.case;
    let connection = case
        .scheduler
        .worker_connection_ids
        .lock()
        .remove(W1)
        .expect("W1 has a connection");

    assert_withdrawn_from(case, W1, &chain.a).await;
    assert_eq!(case.dispatched_jobs_of(A).await, vec![]);

    case.scheduler
        .worker_connection_ids
        .lock()
        .insert(W1.to_owned(), connection);
    case.admit_startable_moves().await;
    assert_normal_queue_hands_out(case, W1, &chain.a, &waiting).await;
    case.check("after the requeue").await;
    chain.case.finish().await;
}

#[tokio::test]
async fn c62_a_rejection_racing_the_claim_closes_the_claimed_row() {
    let (chain, waiting) = chain_with_a_committed_on(W1).await;
    let case = &chain.case;

    case.reject(W1, &chain.a).await;

    assert!(case.last_inputs_committed(W1).await.is_none());
    let rows = case.dispatched_jobs_of(A).await;
    let [row] = rows.as_slice() else {
        panic!("one dispatch row of A, got {}", rows.len());
    };
    assert_eq!(row.id, waiting.assignment_id);
    assert!(row.finished_at.is_some(), "the claimed row is closed");
    assert!(
        !case
            .scheduler
            .owns_dispatch(W1, &chain.a, waiting.assignment_id)
            .await
            .unwrap()
    );
    assert!(!case.tracked(&chain.a).await);
    assert_eq!(case.pool_reserved_cores(W1).await, 0);
    assert_eq!(case.sb(A).await.status, BuildStatus::Queued);
    case.check("after the rejection").await;
    chain.case.finish().await;
}

#[tokio::test]
async fn c63_a_commit_carries_no_input_closure_rows() {
    let chain = chain_with_b_building_on_worker_with_three_core_snapshot(W1).await;
    let case = &chain.case;
    report_b_output(&chain, W1).await;
    assert_eq!(case.last_assign_job(W1).await.job_id, chain.a);
    case.commit_nar(output_nar(B, B_OUT)).await;
    case.admit_startable_moves().await;

    let claimed = case.process_queued_dispatch(W1).await;

    let [committed] = claimed.as_slice() else {
        panic!("W1 claims A only, got {}", claimed.len());
    };
    assert_eq!(committed.job_id(), chain.a);
    assert!(
        committed.input_closure_rows.is_empty(),
        "{:?}",
        committed.input_closure_rows
    );
    chain.case.finish().await;
}

#[tokio::test]
async fn c64_an_abort_after_the_commit_carries_the_reason_of_the_caller() {
    let chain = chain_with_b_building_on_worker_with_three_core_snapshot(W1).await;
    let case = &chain.case;
    report_b_output(&chain, W1).await;
    assert_eq!(case.last_assign_job(W1).await.job_id, chain.a);
    complete_input_build(&chain, W1).await;
    case.admit_startable_moves().await;

    assert!(
        case.scheduler
            .abort_job(W1, chain.a.clone(), "the caller's reason".to_owned())
            .await
    );

    assert_eq!(
        case.last_abort_job_with_reason(W1).await,
        Some((chain.a.clone(), "the caller's reason".to_owned()))
    );
    assert_eq!(case.pool_reserved_cores(W1).await, 0);
    case.check("after the abort").await;
    chain.case.finish().await;
}
