/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::store_path_content_variant_reader_choice::{
    StorePathContentVariantReader, StorePathInputClosureHashes,
    get_content_variants_served_by_binary_cache_for_store_path_hashes,
    get_trusted_content_variant_for_each_store_path_hash_for_project_shared_build_or_binary_cache,
};
use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::{AttemptFailureReason, AttemptOutcome};
use gradient_entity::commit;
use gradient_entity::dispatched_job::DispatchedJobOutcome;
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_entity::evaluation_message::MessageLevel;
use gradient_entity::ids::{CacheId, EvaluationId};
use gradient_fixtures::shape::{Shape, shape};
use gradient_graph::NarCommit;
use gradient_graph::read_derivation_from_trusted_nar::{
    TrustedDerivationFiles, VerifiedDerivationCache,
};
use gradient_test_support::derivation_file_from_reported_facts::DerivationFileFromReportedFacts;
use gradient_types::vec_to_hex;
use gradient_types::waiting_reason::{EvalCapability, UnmetRequirement, WaitingReason};
use gradient_wire::types::{
    BuildFailureKind, DiscoveredDerivation, FlakeInputOverride, FlakeJob, FlakeSource, FlakeStep,
    InputUpdateSpec, JobKind, VmKind,
};

use super::{
    A, A_OUT, ARM, B, B_OUT, C, C_OUT, CaseShapes, D, D_OUT, REPOSITORY, S_OUT, SchedulerCase, X86,
    ago, attr_of, drv, drv_nar, eval_key, failure, output_nar, store_path, w_all, w_build, w_eval,
    w_network, w_network_eval, w_network_secrets, with_attr, with_output, with_references,
    x86_64_linux_vm_kind,
};
use crate::ReportedTimeline;
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, TransactionTrait};
use std::sync::Arc;
use std::time::Duration;

const SSH_REPOSITORY: &str = "git+ssh://git@example.invalid/repo.git";
const HTTPS_REPOSITORY_URL_WITH_STORED_PROJECT_CREDENTIAL: &str =
    "https://example.invalid/repo.git";

const W1: &str = "w1";
const W2: &str = "w2";
const W3: &str = "w3";
const PROXY: &str = "proxy";

#[tokio::test]
async fn q01_a_queued_evaluation_becomes_one_pending_job_with_wildcards_and_overrides() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evalq(e1)
            .wildcard("pkg.*")
            .input_override("nixpkgs", "github:a/b"),
    )
    .await;
    case.connect(W1, w_all()).await;
    let key = eval_key(e1);

    case.assign_queued_evals().await;
    assert!(case.pending(&key).await, "after 1: pending(eval:E1)");
    assert_eq!(case.signals(W1), vec![], "after 1: signals(W1)");
    assert_eq!(case.assignments(&key).await, vec![], "after 1: dj == []");
    case.check("step 1").await;

    case.assign_queued_evals().await;
    assert_eq!(case.totals().await.pending, 1, "after 2: counts().pending");
    assert_eq!(case.signals(W1), vec![], "after 2: signals(W1)");
    case.check("step 2").await;

    let job = flake_job(&case, &key).await;
    assert_eq!(
        (
            job.steps,
            job.source,
            job.wildcards,
            job.input_overrides,
            job.input_update
        ),
        (
            all_steps(),
            FlakeSource::Repository {
                url: REPOSITORY.into(),
                commit: commit_of(&case, e1).await,
                fetch_submodules: false,
            },
            vec!["pkg.*".to_owned()],
            vec![FlakeInputOverride {
                input_name: "nixpkgs".into(),
                url: Some("github:a/b".into()),
            }],
            None,
        ),
        "after 3: the job"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn queued_evaluation_flake_job_has_project_id() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1)).await;
    case.connect(W1, w_all()).await;

    case.assign_queued_evals().await;

    let project = case.db.project_of(e1).await.to_string();
    assert_eq!(
        flake_job(&case, &eval_key(e1)).await.project_id,
        Some(project)
    );
    case.finish().await;
}

#[tokio::test]
async fn q02_an_evaluation_without_commit_or_without_task_is_skipped() {
    let (e1, e2, e3) = (
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
    );
    let case = SchedulerCase::start(
        shape()
            .evalq(e1)
            .without_commit()
            .evalq(e2)
            .without_task()
            .evalq(e3),
    )
    .await;
    case.connect(W1, w_all()).await;

    case.assign_queued_evals().await;
    assert!(
        !case.pending(&eval_key(e1)).await,
        "after 1: pending(eval:E1)"
    );
    assert!(
        !case.pending(&eval_key(e2)).await,
        "after 1: pending(eval:E2)"
    );
    assert!(
        case.pending(&eval_key(e3)).await,
        "after 1: pending(eval:E3)"
    );
    assert_eq!(case.totals().await.pending, 1, "after 1: counts().pending");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn q03_an_evaluation_with_an_open_eval_row_is_not_picked_even_by_a_fresh_core() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evalq(e1)
            .eval_assignment()
            .by_worker("worker")
            .dispatched_at(ago(600)),
    )
    .await;
    case.connect(W1, w_all()).await;
    let key = eval_key(e1);

    case.assign_queued_evals().await;
    assert!(!case.pending(&key).await, "after 1: pending(eval:E1)");
    assert_eq!(case.signals(W1), vec![], "after 1: signals(W1)");
    case.check("step 1").await;

    case.respawn_core().await;
    case.assign_queued_evals().await;
    assert!(!case.pending(&key).await, "after 2: pending(eval:E1)");
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn q04_an_idle_evaluation_only_worker_splits_the_pass_and_without_one_no_split() {
    let (e1, e2, e3) = (
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
    );
    let case = SchedulerCase::start(shape().evalq(e1).evalq(e2)).await;
    case.connect(W1, w_network_eval()).await;
    case.connect(W2, w_eval()).await;

    case.assign_queued_evals().await;
    for e in [e1, e2] {
        assert_eq!(
            flake_job(&case, &eval_key(e)).await.steps,
            vec![FlakeStep::FetchFlake],
            "after 1: steps of the pending job of {e}"
        );
    }
    case.check("step 1").await;

    case.seed(shape().evalq(e3)).await;
    let taken = case.request_job(W2, JobKind::Flake).await;
    assert!(
        taken.is_none(),
        "after 2: result == nothing, got {:?}",
        taken.map(|a| a.job_id().to_owned())
    );
    case.check("step 2").await;

    case.disconnect(W2).await;
    case.assign_queued_evals().await;
    assert_eq!(
        flake_job(&case, &eval_key(e3)).await.steps,
        all_steps(),
        "after 3: steps of the pending job of E3"
    );
    for e in [e1, e2] {
        assert_eq!(
            flake_job(&case, &eval_key(e)).await.steps,
            vec![FlakeStep::FetchFlake],
            "after 3: steps of the pending job of {e} unchanged"
        );
    }
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn q05_an_evaluation_only_worker_running_a_job_causes_no_split() {
    let (e1, e2, e3) = (
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
    );
    let case = SchedulerCase::start(shape().evalq(e1).evalq(e2)).await;
    case.connect(W1, w_network_eval()).await;
    case.connect(W2, w_eval()).await;
    let key = eval_key(e1);

    case.assign_queued_evals().await;
    case.check("step 1").await;

    let fetch = case
        .request_job(W1, JobKind::Flake)
        .await
        .expect("after 2: W1 gets the fetch job of E1");
    assert_eq!(fetch.job_id(), key, "after 2: the fetch job of E1");
    case.report_flake_source(W1, &key, &store_path(S_OUT, "s"))
        .await;
    case.complete(W1, &key, fetch.assignment_id(), Vec::new(), 1)
        .await;
    case.check("step 2").await;

    case.assign_queued_evals().await;
    let follow_up = case.request_job(W2, JobKind::Flake).await;
    assert_eq!(
        follow_up.map(|a| a.job_id().to_owned()),
        Some(key.clone()),
        "after 3: W2 takes the follow-up of E1"
    );
    assert_eq!(
        case.active(&key).await.as_deref(),
        Some(W2),
        "after 3: active(eval:E1)"
    );
    case.check("step 3").await;

    case.seed(shape().evalq(e3)).await;
    case.assign_queued_evals().await;
    assert_eq!(
        flake_job(&case, &eval_key(e3)).await.steps,
        all_steps(),
        "after 4: the pending job of E3 has all three steps"
    );
    case.check("step 4").await;

    case.finish().await;
}

#[tokio::test]
async fn q06_a_store_path_repository_yields_a_cached_source_that_still_fetches() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).repository("/nix/store/abc-source")).await;
    case.connect(W1, w_all()).await;
    let key = eval_key(e1);

    case.assign_queued_evals().await;
    let job = flake_job(&case, &key).await;
    assert_eq!(
        (job.steps, job.source),
        (
            all_steps(),
            FlakeSource::Cached {
                store_path: "/nix/store/abc-source".into(),
                commit: None,
            },
        ),
        "after 1: the candidate's job"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn q07_an_input_update_evaluation_is_queued_on_its_base_commit_with_the_update() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evalq(e1)
            .input_update("c0", "g", &["nixpkgs"], false)
            .evaluation_kind(EvaluationKind::InputUpdate),
    )
    .await;
    case.connect(W1, w_all()).await;
    let key = eval_key(e1);

    case.assign_queued_evals().await;
    let job = flake_job(&case, &key).await;
    assert_eq!(
        (job.source, job.input_update),
        (
            FlakeSource::Repository {
                url: REPOSITORY.into(),
                commit: "c0".into(),
                fetch_submodules: false,
            },
            Some(InputUpdateSpec {
                generator: "g".into(),
                inputs: vec!["nixpkgs".into()],
                discover_only: false,
            }),
        ),
        "after 1: job.source and job.input_update"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn q08_a_fetch_step_needs_network_and_an_evaluation_step_needs_eval() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(shape().evalq(e1).evalq(e2)).await;
    case.connect(W1, w_network()).await;
    case.connect(W2, w_eval()).await;
    let key = eval_key(e1);

    case.assign_queued_evals().await;
    case.check("step 1").await;

    let evaluator = case.request_job(W2, JobKind::Flake).await;
    assert!(evaluator.is_none(), "after 2: W2 gets nothing");
    case.check("step 2").await;

    let fetch = case
        .request_job(W1, JobKind::Flake)
        .await
        .expect("after 3: W1 gets the fetch job of E1");
    assert_eq!(fetch.job_id(), key, "after 3: the fetch job of E1");
    case.report_flake_source(W1, &key, &store_path(S_OUT, "s"))
        .await;
    case.complete(W1, &key, fetch.assignment_id(), Vec::new(), 1)
        .await;
    case.check("step 3").await;

    case.assign_queued_evals().await;
    let evaluation = case.request_job(W2, JobKind::Flake).await;
    assert_eq!(
        evaluation.as_ref().map(|j| j.job_id().to_owned()),
        Some(key.clone()),
        "after 4: W2 gets the evaluation job of E1"
    );
    let fetch = case.request_job(W1, JobKind::Flake).await;
    assert_eq!(
        fetch.as_ref().map(|j| j.job_id().to_owned()),
        Some(eval_key(e2)),
        "after 4: W1 gets the fetch job of E2"
    );
    case.check("step 4").await;

    case.finish().await;
}

#[tokio::test]
async fn a_waiting_evaluation_is_queued_again_when_an_eval_worker_connects_to_another_instance() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1)).await;
    case.connect(W1, w_build()).await;
    case.refresh_waiting_state().await;
    assert_eq!(waiting_state(&case, e1).await.0, EvaluationStatus::Waiting);

    let second = case.second_instance().await;
    second
        .connect_for_projects(W2, w_all(), &[case.db.project_of(e1).await])
        .await;
    second
        .scheduler
        .publish_changed_worker_states()
        .await
        .expect("the second instance writes its worker state");
    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (EvaluationStatus::Queued, None)
    );

    second.finish().await;
    case.finish().await;
}

#[tokio::test]
async fn q09_a_queued_evaluation_without_an_eval_worker_waits_until_one_connects() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1)).await;
    case.connect(W1, w_build()).await;

    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (
            EvaluationStatus::Waiting,
            Some(WaitingReason::eval_workers(EvalCapability::Eval, 1)),
        ),
        "after 1: evaluation(E1)"
    );
    case.check("step 1").await;

    let updated_at = case.evaluation(e1).await.updated_at;
    case.refresh_waiting_state().await;
    assert_eq!(
        case.evaluation(e1).await.updated_at,
        updated_at,
        "after 2: evaluation(E1).updated_at unchanged"
    );
    case.check("step 2").await;

    case.connect(W2, w_all()).await;
    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (EvaluationStatus::Queued, None),
        "after 3: evaluation(E1)"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn an_evaluation_starts_waiting_no_longer_when_a_proxy_can_start_vms() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1)).await;
    let without_workers = (
        EvaluationStatus::Waiting,
        Some(WaitingReason::eval_workers(EvalCapability::Eval, 0)),
    );
    case.connect_proxy_with_vm_kinds(PROXY, Vec::new()).await;
    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        without_workers,
        "after 1: the proxy session does not count as a worker"
    );

    case.scheduler
        .set_vm_kinds(PROXY, vec![x86_64_linux_vm_kind()])
        .await
        .expect("the VM kinds are stored");
    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (EvaluationStatus::Queued, None),
        "after 2: evaluation(E1)"
    );

    case.finish().await;
}

#[tokio::test]
async fn vm_kinds_outlive_a_respawn_of_the_scheduler_core() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1)).await;
    case.connect_proxy_with_vm_kinds(PROXY, vec![x86_64_linux_vm_kind()])
        .await;

    case.respawn_core().await;
    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await.0,
        EvaluationStatus::Waiting,
        "after 1: the proxy is not connected to the new core"
    );

    case.reattach(PROXY, &[]).await;
    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (EvaluationStatus::Queued, None),
        "after 2: evaluation(E1)"
    );
    case.finish().await;
}

#[tokio::test]
async fn vm_kinds_of_a_drained_proxy_do_not_count() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1)).await;
    case.connect_proxy_with_vm_kinds(PROXY, vec![x86_64_linux_vm_kind()])
        .await;

    case.scheduler
        .mark_worker_draining_by_admin(PROXY)
        .await
        .expect("the drain is stored");
    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await.0,
        EvaluationStatus::Waiting,
        "after 1: status of evaluation(E1)"
    );

    case.scheduler
        .cancel_worker_admin_drain(PROXY)
        .await
        .expect("the drain is removed");
    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (EvaluationStatus::Queued, None),
        "after 2: evaluation(E1)"
    );
    case.finish().await;
}

#[tokio::test]
async fn vm_kinds_of_a_proxy_on_another_instance_count() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1)).await;
    case.refresh_waiting_state().await;
    assert_eq!(waiting_state(&case, e1).await.0, EvaluationStatus::Waiting);

    let second = case.second_instance().await;
    second
        .connect_proxy_with_vm_kinds(PROXY, vec![x86_64_linux_vm_kind()])
        .await;
    second
        .authorize(PROXY, &[case.db.project_of(e1).await])
        .await;
    second
        .scheduler
        .publish_changed_worker_states()
        .await
        .expect("the second instance writes its worker state");
    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (EvaluationStatus::Queued, None)
    );

    second.finish().await;
    case.finish().await;
}

fn arm_build_waiting_for_a_worker(e1: EvaluationId) -> Shape {
    let unmet = UnmetRequirement {
        architecture: ARM.into(),
        required_features: Vec::new(),
        build_count: 1,
    };
    shape()
        .one(e1, A, A_OUT)
        .system(ARM)
        .evaluation_status(EvaluationStatus::Waiting)
        .waiting_reason(WaitingReason::workers(vec![unmet], 1, vec![X86.into()]).to_json())
}

#[tokio::test]
async fn a_build_is_not_aborted_while_a_vm_kind_can_run_it() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(arm_build_waiting_for_a_worker(e1)).await;
    case.connect(W1, w_all()).await;
    let arm_vm = VmKind {
        architectures: vec![ARM.into()],
        ..x86_64_linux_vm_kind()
    };
    case.connect_proxy_with_vm_kinds(PROXY, vec![arm_vm]).await;
    case.backdate_evaluation(e1, ago(301)).await;

    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (EvaluationStatus::Building, None)
    );
    assert_eq!(case.sb(A).await.status, BuildStatus::Queued);

    case.finish().await;
}

#[tokio::test]
async fn a_build_is_aborted_after_the_grace_with_an_empty_vm_kind_list() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(arm_build_waiting_for_a_worker(e1)).await;
    case.connect(W1, w_all()).await;
    case.connect_proxy_with_vm_kinds(PROXY, Vec::new()).await;
    case.backdate_evaluation(e1, ago(301)).await;

    case.refresh_waiting_state().await;
    assert_eq!(case.evaluation(e1).await.status, EvaluationStatus::Aborted);
    assert_eq!(case.sb(A).await.status, BuildStatus::Aborted);

    case.finish().await;
}

#[tokio::test]
async fn q25_parked_eval_job_is_not_given_to_a_connecting_worker_until_requeued() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1)).await;
    let key = eval_key(e1);

    case.assign_queued_evals().await;
    assert!(case.pending(&key).await, "after 1: pending(eval:E1)");
    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (
            EvaluationStatus::Waiting,
            Some(WaitingReason::eval_workers(EvalCapability::Eval, 0)),
        ),
        "after 1: evaluation(E1)"
    );
    case.check("step 1").await;

    case.connect(W1, w_all()).await;
    assert!(
        case.request_job(W1, JobKind::Flake).await.is_none(),
        "after 2: W1 gets no job of the waiting E1"
    );
    assert_eq!(case.assignments(&key).await, vec![], "after 2: dj == []");
    case.check("step 2").await;

    case.refresh_waiting_state().await;
    case.assign_queued_evals().await;
    assert_eq!(
        case.request_job(W1, JobKind::Flake)
            .await
            .map(|a| a.job_id().to_owned()),
        Some(key),
        "after 3: W1 gets the eval job of the queued E1"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn q10_a_fetching_evaluation_without_a_network_worker_waits_on_network() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evalq(e1)
            .evaluation_status(EvaluationStatus::Fetching),
    )
    .await;
    case.connect(W2, w_eval()).await;

    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (
            EvaluationStatus::Waiting,
            Some(WaitingReason::eval_workers(EvalCapability::Network, 1)),
        ),
        "after 1: evaluation(E1)"
    );
    case.check("step 1").await;

    case.connect(W1, w_network_eval()).await;
    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (EvaluationStatus::Queued, None),
        "after 2: evaluation(E1)"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn q11_a_building_evaluation_without_a_fitting_worker_waits_until_one_fits() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .one(e1, A, A_OUT)
            .system(ARM)
            .feature("big-parallel"),
    )
    .await;
    case.connect(W1, w_all()).await;

    case.admit_startable_moves().await;
    case.refresh_waiting_state().await;
    let unmet = UnmetRequirement {
        architecture: ARM.into(),
        required_features: vec!["big-parallel".into()],
        build_count: 1,
    };
    assert_eq!(
        waiting_state(&case, e1).await,
        (
            EvaluationStatus::Waiting,
            Some(WaitingReason::workers(vec![unmet], 1, vec![X86.into()])),
        ),
        "after 1: evaluation(E1)"
    );
    assert!(
        case.pending(&case.key(A).await).await,
        "after 1: pending(build:A)"
    );
    case.signals(W1);
    case.check("step 1").await;

    case.capabilities(W1, w_all().arch(&[X86, ARM]).features(&["big-parallel"]))
        .await;
    case.signals(W1);
    case.check("step 2").await;

    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (EvaluationStatus::Building, None),
        "after 3: evaluation(E1)"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn q11b_a_kick_admits_the_build_and_leaves_the_waiting_reason_to_the_timer_pass() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .one(e1, A, A_OUT)
            .system(ARM)
            .feature("big-parallel"),
    )
    .await;
    case.connect(W1, w_all()).await;

    case.build_kick_pass().await;
    assert!(
        case.pending(&case.key(A).await).await,
        "after 1: pending(build:A)"
    );
    assert_eq!(
        waiting_state(&case, e1).await,
        (EvaluationStatus::Building, None),
        "after 1: evaluation(E1)"
    );
    case.signals(W1);
    case.check("step 1").await;

    case.build_timer_pass(false).await;
    let unmet = UnmetRequirement {
        architecture: ARM.into(),
        required_features: vec!["big-parallel".into()],
        build_count: 1,
    };
    assert_eq!(
        waiting_state(&case, e1).await,
        (
            EvaluationStatus::Waiting,
            Some(WaitingReason::workers(vec![unmet], 1, vec![X86.into()])),
        ),
        "after 2: evaluation(E1)"
    );
    case.signals(W1);
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn q12_a_graph_stuck_evaluation_heals_once_the_drv_is_committed() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .inputs_recorded()
            .probed()
            .entry_point(&attr_of(A))
            .job()
            .output(A_OUT),
    )
    .await;
    case.connect(W1, w_all()).await;

    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (
            EvaluationStatus::Waiting,
            Some(WaitingReason::graph_stuck(1)),
        ),
        "after 1: evaluation(E1)"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Created,
        "after 1: sb(A).status"
    );
    case.check("step 1").await;

    case.commit_nar(drv_nar(A)).await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 2: sb(A).status"
    );
    case.check("step 2").await;

    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (EvaluationStatus::Building, None),
        "after 3: evaluation(E1)"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn q13_a_server_drain_makes_evaluations_wait_and_its_end_returns_them() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(shape().evalq(e1).one(e2, A, A_OUT)).await;
    case.connect(W1, w_all()).await;

    case.drain_server(true).await;
    case.refresh_waiting_state().await;
    for e in [e1, e2] {
        assert_eq!(
            waiting_state(&case, e).await,
            (EvaluationStatus::Waiting, Some(WaitingReason::Draining)),
            "after 1: evaluation({e})"
        );
    }
    case.check("step 1").await;

    case.drain_server(false).await;
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Queued,
        "after 2: evaluation(E1).status"
    );
    assert_eq!(
        case.evaluation(e2).await.status,
        EvaluationStatus::Building,
        "after 2: evaluation(E2).status, its walk had finished"
    );
    case.check("step 2").await;

    case.refresh_waiting_state().await;
    assert_eq!(
        case.evaluation(e2).await.status,
        EvaluationStatus::Building,
        "after 3: evaluation(E2).status"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn evaluation_result_saved_while_server_drained() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1)).await;
    let key = eval_key(e1);
    case.evalrun(W1, e1).await;
    case.advance_evaluation(W1, &key, EvaluationStatus::EvaluatingDerivation)
        .await;
    case.drain_server(true).await;
    case.refresh_waiting_state().await;
    assert_eq!(case.evaluation(e1).await.status, EvaluationStatus::Waiting);

    case.report_eval_result(W1, &key, vec![with_attr(drv(A, &[]), "a")])
        .await;
    assert_eq!(case.db.entry_points(e1).await.len(), 1);

    case.check("result saved").await;
    case.finish().await;
}

#[tokio::test]
async fn q14_the_waiting_pass_leaves_full_cache_storage_and_a_still_missing_cache_alone() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(
        shape()
            .evalq(e1)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(WaitingReason::CacheStorageFull.to_json())
            .evaluation(e2)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(WaitingReason::NoCache.to_json()),
    )
    .await;
    case.connect(W1, w_all()).await;
    let before = (case.evaluation(e1).await, case.evaluation(e2).await);

    case.refresh_waiting_state().await;
    case.assign_queued_evals().await;
    assert_eq!(
        (case.evaluation(e1).await, case.evaluation(e2).await),
        before,
        "after 1: evaluation(E1), evaluation(E2) unchanged"
    );
    assert_eq!(case.totals().await.pending, 0, "after 1: pending == none");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn q22_the_waiting_pass_names_a_missing_cache_before_missing_workers_and_resumes_with_one() {
    let (e1, e2, e3) = (
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
    );
    let case = SchedulerCase::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(WaitingReason::eval_workers(EvalCapability::Eval, 0).to_json())
            .evalq(e2)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(WaitingReason::NoCache.to_json())
            .evalq(e3)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(WaitingReason::NoCache.to_json()),
    )
    .await;

    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (EvaluationStatus::Waiting, Some(WaitingReason::NoCache)),
        "after 1: evaluation(E1) names the missing cache first"
    );
    assert_eq!(
        waiting_state(&case, e2).await,
        (
            EvaluationStatus::Waiting,
            Some(WaitingReason::eval_workers(EvalCapability::Eval, 0)),
        ),
        "after 1: evaluation(E2) has a cache and now waits for workers"
    );
    case.check("step 1").await;

    case.connect(W1, w_all()).await;
    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e2).await,
        (EvaluationStatus::Queued, None),
        "after 2: evaluation(E2)"
    );
    assert_eq!(
        waiting_state(&case, e3).await,
        (EvaluationStatus::Queued, None),
        "after 2: evaluation(E3)"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn q15_a_long_graph_stuck_evaluation_spawns_one_drv_recovery_evaluation() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(WaitingReason::graph_stuck(1).to_json())
            .derivation(A)
            .inputs_recorded()
            .probed()
            .entry_point(&attr_of(A))
            .job()
            .output(A_OUT),
    )
    .await;
    case.backdate_evaluation(e1, ago(121)).await;
    let stuck = case.evaluation(e1).await;

    case.recover_drv_stuck_evals().await;
    let recoveries = recoveries_of(&case, e1).await;
    let [recovery] = recoveries.as_slice() else {
        panic!("after 1: a single recovery evaluation, got {recoveries:?}");
    };
    assert_eq!(
        (
            recovery.task,
            recovery.commit,
            recovery.kind,
            recovery.status,
            recovery.concurrent,
            recovery.previous,
        ),
        (
            stuck.task,
            stuck.commit,
            EvaluationKind::DrvRecovery,
            EvaluationStatus::Queued,
            false,
            Some(e1),
        ),
        "after 1: the recovery evaluation R"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Aborted,
        "after 1: evaluation(E1).status"
    );
    case.check("step 1").await;

    case.recover_drv_stuck_evals().await;
    assert_eq!(
        recoveries_of(&case, e1).await.len(),
        1,
        "after 2: no second recovery evaluation"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn an_evaluation_stuck_on_an_input_source_that_was_never_stored_is_evaluated_again() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(WaitingReason::graph_stuck(1).to_json())
            .derivation(A)
            .drv_cached()
            .inputs_recorded()
            .input_source(&format!("{D}-src"))
            .probed()
            .entry_point(&attr_of(A))
            .job()
            .output(A_OUT),
    )
    .await;
    case.backdate_evaluation(e1, ago(121)).await;

    case.recover_drv_stuck_evals().await;
    assert_eq!(
        recoveries_of(&case, e1).await.len(),
        1,
        "after 1: a recovery evaluation that parses the derivation again"
    );
    assert!(
        !case.db.derivation(A).await.inputs_recorded,
        "after 1: derivation(A).inputs_recorded"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn q16_the_reheal_thaws_an_aborted_build_and_leaves_failures_that_repeat() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(WaitingReason::graph_stuck(1).to_json())
            .derivation(A)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .entry_point(&attr_of(A))
            .job()
            .output(A_OUT)
            .depends_on(B)
            .build_status(BuildStatus::DependencyFailed)
            .derivation(B)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .job()
            .output(B_OUT)
            .build_status(BuildStatus::Aborted)
            .derivation(D)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .entry_point(&attr_of(D))
            .job()
            .build_status(BuildStatus::FailedTimeout)
            .attempt(
                AttemptOutcome::Failed,
                Some(AttemptFailureReason::WallClockTimeout),
            )
            .derivation(C)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .entry_point(&attr_of(C))
            .job()
            .output(C_OUT)
            .build_status(BuildStatus::FailedPermanent)
            .attempt(
                AttemptOutcome::Failed,
                Some(AttemptFailureReason::BuilderNonzero),
            ),
    )
    .await;

    case.reheal_graph_stuck_evals().await;
    let (a, b, c) = (case.sb(A).await, case.sb(B).await, case.sb(C).await);
    assert_eq!(
        (b.status, b.attempt),
        (BuildStatus::Queued, 0),
        "after 1: sb(B) status and attempt"
    );
    assert_eq!(
        case.sb(D).await.status,
        BuildStatus::FailedTimeout,
        "after 1: sb(D).status"
    );
    assert_eq!(
        c.status,
        BuildStatus::FailedPermanent,
        "after 1: sb(C).status"
    );
    assert_eq!(a.status, BuildStatus::Created, "after 1: sb(A).status");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn q17_startup_recovery_keeps_open_rows_and_their_work() {
    let (e1, e2, e3) = (
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
    );
    let case = SchedulerCase::start(interrupted(e1, e2, e3)).await;
    let keys = [case.key(A).await, eval_key(e2), case.key(B).await];

    case.startup_recovery().await;
    for key in &keys {
        let closings: Vec<_> = case
            .assignments(key)
            .await
            .into_iter()
            .map(|row| (row.finished_at.is_some(), row.outcome))
            .collect();
        assert_eq!(
            closings,
            vec![(false, None)],
            "after 1: dj({key}) stays open"
        );
    }
    for path in [A, B] {
        let outcomes: Vec<_> = case
            .attempts(path)
            .await
            .into_iter()
            .map(|t| t.outcome)
            .collect();
        assert_eq!(
            outcomes,
            vec![AttemptOutcome::Running],
            "after 1: att({path})"
        );
    }
    assert_eq!(
        (case.sb(A).await.status, case.sb(B).await.status),
        (BuildStatus::Building, BuildStatus::Building),
        "after 1: sb(A).status, sb(B).status"
    );
    assert_eq!(
        (
            case.evaluation(e1).await.status,
            case.evaluation(e2).await.status,
            case.evaluation(e3).await.status,
        ),
        (
            EvaluationStatus::Building,
            EvaluationStatus::EvaluatingDerivation,
            EvaluationStatus::Building,
        ),
        "after 1: evaluation(E1), evaluation(E2), evaluation(E3) status"
    );
    case.check("step 1").await;

    case.finish().await;
}

fn interrupted(e1: EvaluationId, e2: EvaluationId, e3: EvaluationId) -> Shape {
    shape()
        .one(e1, A, A_OUT)
        .build_status(BuildStatus::Building)
        .attempt(AttemptOutcome::Running, None)
        .open_assignment()
        .by_worker("w-old")
        .dispatched_at(ago(60))
        .evalq(e2)
        .evaluation_status(EvaluationStatus::EvaluatingDerivation)
        .eval_assignment()
        .by_worker("w-old")
        .dispatched_at(ago(60))
        .evaluation(e3)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(B)
        .inputs_recorded()
        .probed()
        .entry_point(&attr_of(B))
        .job()
        .output(B_OUT)
        .build_status(BuildStatus::Building)
        .attempt(AttemptOutcome::Running, None)
        .open_assignment()
}

fn all_steps() -> Vec<FlakeStep> {
    vec![
        FlakeStep::FetchFlake,
        FlakeStep::EvaluateFlake,
        FlakeStep::EvaluateDerivations,
    ]
}

async fn flake_job(case: &SchedulerCase, key: &str) -> FlakeJob {
    case.pending_flake_job(key)
        .await
        .unwrap_or_else(|| panic!("{key} is a pending eval job"))
}

async fn commit_of(case: &SchedulerCase, evaluation: EvaluationId) -> String {
    let id = case.evaluation(evaluation).await.commit;
    let row = case
        .db
        .find::<commit::Entity>(id)
        .await
        .unwrap_or_else(|| panic!("no commit {id}"));
    vec_to_hex(&row.hash)
}

async fn waiting_state(
    case: &SchedulerCase,
    evaluation: EvaluationId,
) -> (EvaluationStatus, Option<WaitingReason>) {
    let row = case.evaluation(evaluation).await;
    (
        row.status,
        row.waiting_reason
            .as_ref()
            .and_then(WaitingReason::from_json),
    )
}

#[tokio::test]
async fn q23_failed_drv_recovery_insertion_does_not_abort_stuck_evaluation_and_next_pass_creates_recovery()
 {
    use sea_orm::ConnectionTrait;

    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(WaitingReason::graph_stuck(1).to_json())
            .derivation(A)
            .inputs_recorded()
            .probed()
            .entry_point(&attr_of(A))
            .job()
            .output(A_OUT),
    )
    .await;
    case.backdate_evaluation(e1, ago(121)).await;

    let db = case.db.connection();
    db.execute_unprepared(
        "CREATE FUNCTION refuse_evaluation_insert() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused'; END $$; \
         CREATE TRIGGER refuse_evaluation_insert BEFORE INSERT ON evaluation \
         FOR EACH ROW EXECUTE FUNCTION refuse_evaluation_insert();",
    )
    .await
    .expect("the trigger installs");
    case.recover_drv_stuck_evals().await;
    assert!(
        recoveries_of(&case, e1).await.is_empty(),
        "after 1: no recovery evaluation"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Waiting,
        "after 1: evaluation(E1).status"
    );

    db.execute_unprepared("DROP TRIGGER refuse_evaluation_insert ON evaluation;")
        .await
        .expect("the trigger drops");
    case.recover_drv_stuck_evals().await;
    assert_eq!(
        recoveries_of(&case, e1).await.len(),
        1,
        "after 2: one recovery evaluation"
    );
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Aborted,
        "after 2: evaluation(E1).status"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn q24_blocked_unproducible_drv_does_not_spawn_recovery_when_cache_available_nar_present_deps_blocking_or_building()
 {
    let variants: [fn(Shape) -> Shape; 4] = [
        |shape| shape.cache_available().build_status(BuildStatus::Queued),
        |shape| shape.drv_cached().build_status(BuildStatus::Queued),
        |shape| shape.build_status(BuildStatus::Building),
        |shape| {
            shape
                .depends_on(B)
                .derivation(B)
                .inputs_recorded()
                .probed()
                .output(B_OUT)
                .build_status(BuildStatus::Building)
        },
    ];
    for apply in variants {
        let e1 = EvaluationId::now_v7();
        let case = SchedulerCase::start(apply(
            shape()
                .evaluation(e1)
                .evaluation_status(EvaluationStatus::Waiting)
                .waiting_reason(WaitingReason::graph_stuck(1).to_json())
                .derivation(A)
                .inputs_recorded()
                .probed()
                .entry_point(&attr_of(A))
                .job()
                .output(A_OUT),
        ))
        .await;
        case.backdate_evaluation(e1, ago(121)).await;

        case.recover_drv_stuck_evals().await;

        assert!(recoveries_of(&case, e1).await.is_empty());
        case.finish().await;
    }
}

#[tokio::test]
async fn q32_stuck_runtime_dependency_without_inputs_spawns_one_recovery() {
    let variants = [
        (
            (|shape: Shape| {
                shape
                    .runtime_depends_on(B)
                    .derivation(B)
                    .output(B_OUT)
                    .job()
            }) as fn(Shape) -> Shape,
            1,
        ),
        (
            |shape| shape.runtime_depends_on(B).derivation(B).output(B_OUT),
            1,
        ),
        (
            |shape| {
                shape
                    .runtime_depends_on(B)
                    .derivation(B)
                    .output(B_OUT)
                    .job()
                    .cache_available()
                    .build_status(BuildStatus::Queued)
            },
            0,
        ),
        (
            |shape| {
                shape
                    .runtime_depends_on(B)
                    .derivation(B)
                    .inputs_recorded()
                    .probed()
                    .output(B_OUT)
                    .drv_cached()
                    .build_status(BuildStatus::Queued)
            },
            0,
        ),
    ];
    for (variant, (apply, recoveries)) in variants.into_iter().enumerate() {
        let e1 = EvaluationId::now_v7();
        let case = SchedulerCase::start(apply(
            shape()
                .evaluation(e1)
                .evaluation_status(EvaluationStatus::Waiting)
                .waiting_reason(WaitingReason::graph_stuck(1).to_json())
                .derivation(A)
                .inputs_recorded()
                .probed()
                .entry_point(&attr_of(A))
                .job()
                .output(A_OUT)
                .drv_cached()
                .build_status(BuildStatus::Queued),
        ))
        .await;
        case.backdate_evaluation(e1, ago(121)).await;

        case.recover_drv_stuck_evals().await;
        case.recover_drv_stuck_evals().await;

        assert_eq!(
            recoveries_of(&case, e1).await.len(),
            recoveries,
            "variant {variant}"
        );
        case.finish().await;
    }
}

#[tokio::test]
async fn q33_unrecorded_build_inputs_wait_on_upstream_then_one_recovery() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .entry_point(&attr_of(A))
            .job()
            .output(A_OUT),
    )
    .await;
    case.connect(W1, w_all()).await;

    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (
            EvaluationStatus::Waiting,
            Some(WaitingReason::upstream_caches(1, Vec::new())),
        ),
        "after 1: evaluation(E1)"
    );

    case.backdate_evaluation(e1, ago(121)).await;
    case.recover_drv_stuck_evals().await;
    case.recover_drv_stuck_evals().await;
    assert_eq!(
        recoveries_of(&case, e1).await.len(),
        1,
        "after 2: recoveries"
    );

    case.finish().await;
}

async fn recoveries_of(
    case: &SchedulerCase,
    evaluation: EvaluationId,
) -> Vec<gradient_entity::evaluation::Model> {
    case.evaluations()
        .await
        .into_iter()
        .filter(|e| e.kind == EvaluationKind::DrvRecovery && e.previous == Some(evaluation))
        .collect()
}

#[tokio::test]
async fn q18_a_fetch_step_of_an_ssh_repository_needs_secrets() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).repository(SSH_REPOSITORY)).await;
    case.connect(W1, w_network()).await;
    case.connect(W2, w_network_secrets()).await;
    case.connect(W3, w_eval()).await;
    let key = eval_key(e1);

    case.assign_queued_evals().await;
    case.check("step 1").await;

    let evaluator = case.request_job(W3, JobKind::Flake).await;
    assert!(evaluator.is_none(), "after 2: W3 gets nothing");
    let without_secrets = case.request_job(W1, JobKind::Flake).await;
    assert!(without_secrets.is_none(), "after 2: W1 gets nothing");
    case.check("step 2").await;

    let fetch = case
        .request_job(W2, JobKind::Flake)
        .await
        .expect("after 3: W2 gets the fetch job of E1");
    assert_eq!(fetch.job_id(), key, "after 3: the fetch job of E1");
    case.report_flake_source(W2, &key, &store_path(S_OUT, "s"))
        .await;
    case.complete(W2, &key, fetch.assignment_id(), Vec::new(), 1)
        .await;
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn https_repository_flake_job_needs_worker_with_secrets() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evalq(e1)
            .repository(HTTPS_REPOSITORY_URL_WITH_STORED_PROJECT_CREDENTIAL),
    )
    .await;
    gradient_db::project_git_https_credentials::upsert(
        &case.db.connection(),
        case.db.project_of(e1).await,
        "example.invalid",
        "x-access-token",
        "encrypted".into(),
        None,
        false,
    )
    .await
    .unwrap();
    case.connect(W1, w_network()).await;
    case.connect(W2, w_network_secrets()).await;
    case.connect(W3, w_eval()).await;
    let key = eval_key(e1);

    case.assign_queued_evals().await;
    case.check("step 1").await;

    let evaluator = case.request_job(W3, JobKind::Flake).await;
    assert!(evaluator.is_none(), "after 2: W3 gets nothing");
    let without_secrets = case.request_job(W1, JobKind::Flake).await;
    assert!(without_secrets.is_none(), "after 2: W1 gets nothing");
    case.check("step 2").await;

    let fetch = case
        .request_job(W2, JobKind::Flake)
        .await
        .expect("after 3: W2 gets the fetch job of E1");
    assert_eq!(fetch.job_id(), key, "after 3: the fetch job of E1");
    case.report_flake_source(W2, &key, &store_path(S_OUT, "s"))
        .await;
    case.complete(W2, &key, fetch.assignment_id(), Vec::new(), 1)
        .await;
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn test_unapproved_fork_pull_request_https_evaluation_withholds_project_secrets_and_git_credentials_and_names_withheld_credentials_in_failure_reason()
 {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evalq(e1)
            .repository(HTTPS_REPOSITORY_URL_WITH_STORED_PROJECT_CREDENTIAL)
            .mark_not_allowed_project_credentials(),
    )
    .await;
    gradient_db::project_git_https_credentials::upsert(
        &case.db.connection(),
        case.db.project_of(e1).await,
        "example.invalid",
        "x-access-token",
        "encrypted".into(),
        None,
        false,
    )
    .await
    .unwrap();
    case.connect(W1, w_network_eval()).await;
    let key = eval_key(e1);

    case.assign_queued_evals().await;
    let fetch = case
        .request_job(W1, JobKind::Flake)
        .await
        .expect("after 1: W1 without secrets gets the fetch job of E1");
    assert_eq!(fetch.job_id(), key, "after 1: the fetch job of E1");
    case.check("step 1").await;

    case.fail(
        W1,
        &key,
        fetch.assignment_id(),
        failure(BuildFailureKind::Permanent).error("clone failed"),
    )
    .await;
    let withheld = crate::exec_secrets::SecretResolutionError::ProjectGitCredentialsWithheldForUnapprovedForkPullRequest
        .to_string();
    let errors: Vec<String> = case
        .messages(e1)
        .await
        .into_iter()
        .filter(|m| m.level == MessageLevel::Error)
        .map(|m| m.message)
        .collect();
    assert!(
        errors
            .iter()
            .any(|m| m.contains("clone failed") && m.contains(&withheld)),
        "after 2: evaluation(E1) error names the withheld credentials, got {errors:?}"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn q19_a_fetching_evaluation_of_an_ssh_repository_waits_on_secrets() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evalq(e1)
            .repository(SSH_REPOSITORY)
            .evaluation_status(EvaluationStatus::Fetching),
    )
    .await;
    case.connect(W1, w_network_eval()).await;

    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (
            EvaluationStatus::Waiting,
            Some(WaitingReason::eval_workers(EvalCapability::Secrets, 1)),
        ),
        "after 1: evaluation(E1)"
    );
    case.check("step 1").await;

    case.connect(W2, w_network_secrets()).await;
    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (EvaluationStatus::Queued, None),
        "after 2: evaluation(E1)"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn a_queued_evaluation_with_a_stored_https_credential_waits_on_secrets_and_splits_the_fetch()
{
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evalq(e1)
            .repository(HTTPS_REPOSITORY_URL_WITH_STORED_PROJECT_CREDENTIAL),
    )
    .await;
    gradient_db::project_git_https_credentials::upsert(
        &case.db.connection(),
        case.db.project_of(e1).await,
        "example.invalid",
        "x-access-token",
        "encrypted".into(),
        None,
        false,
    )
    .await
    .unwrap();
    case.connect(W1, w_network_eval()).await;

    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (
            EvaluationStatus::Waiting,
            Some(WaitingReason::eval_workers(EvalCapability::Secrets, 1)),
        ),
        "after 1: evaluation(E1)"
    );
    case.check("step 1").await;

    case.connect(W2, w_network_secrets()).await;
    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (EvaluationStatus::Queued, None),
        "after 2: evaluation(E1)"
    );
    case.assign_queued_evals().await;
    let fetch = case.request_job(W2, JobKind::Flake).await;
    assert_eq!(
        fetch.map(|job| job.job_id().to_owned()),
        Some(eval_key(e1)),
        "after 2: W2 fetches for W1"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn a_queued_evaluation_without_project_credentials_does_not_wait_on_secrets() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evalq(e1)
            .repository(HTTPS_REPOSITORY_URL_WITH_STORED_PROJECT_CREDENTIAL)
            .mark_not_allowed_project_credentials(),
    )
    .await;
    gradient_db::project_git_https_credentials::upsert(
        &case.db.connection(),
        case.db.project_of(e1).await,
        "example.invalid",
        "x-access-token",
        "encrypted".into(),
        None,
        false,
    )
    .await
    .unwrap();
    case.connect(W1, w_network_eval()).await;

    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (EvaluationStatus::Queued, None),
        "after 1: evaluation(E1)"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn q20_a_build_without_an_upstream_answer_waits_for_the_upstream_caches() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .inputs_recorded()
            .entry_point(&attr_of(A))
            .job()
            .output(A_OUT),
    )
    .await;
    case.connect(W1, w_all()).await;

    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (
            EvaluationStatus::Waiting,
            Some(WaitingReason::upstream_caches(1, Vec::new())),
        ),
        "after 1: evaluation(E1)"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn q20b_a_build_with_a_withdrawn_upstream_answer_waits_for_the_upstream_caches() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .inputs_recorded()
            .probe_withdrawn()
            .entry_point(&attr_of(A))
            .job()
            .output(A_OUT),
    )
    .await;
    case.connect(W1, w_all()).await;

    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (
            EvaluationStatus::Waiting,
            Some(WaitingReason::upstream_caches(1, Vec::new())),
        ),
        "after 1: evaluation(E1)"
    );
    case.check("step 1").await;

    case.finish().await;
}

fn make_fixture_with_dependency_output_stored_only_as_user_upload_and_waiting_dependent_build_in_project_not_reading_cache(
    eq: EvaluationId,
    ep: EvaluationId,
    unread_cache: CacheId,
) -> Shape {
    shape()
        .evaluation(eq)
        .evaluation_status(EvaluationStatus::Completed)
        .derivation(D)
        .output(D_OUT)
        .job()
        .build_status(BuildStatus::Completed)
        .shared_build_option(|b| b.fetchable = true)
        .into_cache(unread_cache)
        .cached_path(D_OUT, "d")
        .mark_uploaded_by_user()
        .evaluation(ep)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(A)
        .inputs_recorded()
        .probed()
        .drv_cached()
        .entry_point(&attr_of(A))
        .job()
        .build_status(BuildStatus::Queued)
        .output(A_OUT)
        .depends_on(D)
}

async fn run_publish_pass_and_graph_consistency_check_until_settled(case: &SchedulerCase) {
    let publish_round = case
        .graph
        .run_publish_round_for_signed_dependency_outputs_of_parent_builds_in_recent_evaluations_until_deadline(
            None,
            gradient_db::caches::demotion::MAX_PUBLISHED_PARENT_BUILDS_PER_SIGNING_PASS,
            std::time::Instant::now() + std::time::Duration::from_secs(60),
        )
        .await;
    assert!(
        publish_round.failure.is_none(),
        "Run publish pass: {:?}",
        publish_round.failure
    );
    case.graph
        .run_consistency_checks()
        .await
        .expect("run periodic checks of graph consistency");
    case.settled().await;
}

#[tokio::test]
async fn build_dependency_output_only_in_unread_cache_is_not_signed_or_served() {
    let (eq, ep) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let (unread_cache, signing_cache_id) = (CacheId::now_v7(), CacheId::now_v7());
    let case = SchedulerCase::start(
        make_fixture_with_dependency_output_stored_only_as_user_upload_and_waiting_dependent_build_in_project_not_reading_cache(
            eq,
            ep,
            unread_cache,
        )
        .into_cache(signing_cache_id)
        .keyed(SchedulerCase::signing_key()),
    )
    .await;
    let project = case.db.project_of(ep).await;

    run_publish_pass_and_graph_consistency_check_until_settled(&case).await;
    assert_eq!(
        case.db
            .signatures(D_OUT)
            .await
            .iter()
            .filter(|row| row.cache == signing_cache_id)
            .count(),
        0,
        "after 1: the cache of the EP project has no signed or placeholder signature row for D_OUT"
    );
    assert!(
        get_content_variants_served_by_binary_cache_for_store_path_hashes(
            &case.db.connection(),
            signing_cache_id,
            &[D_OUT.to_owned()],
        )
        .await
        .expect("served copies are readable")
        .remove(D_OUT)
        .is_none(),
        "after 1: the cache for the EP project does not hand out copies of D_OUT to outside readers."
    );
    case.check("step 1").await;

    case.connect(W1, w_all()).await;
    case.refresh_waiting_state().await;
    case.build_kick_pass().await;
    assert!(
        case.pending(&case.key(A).await).await,
        "after 2: A single assign pass offers build:A. The seed check of SchedulerCase::start must compare against the declared status Queued. Production runs also record build:A as Queued. This value is the target of the check, not a free choice of the fixture."
    );
    let assignment_for_w1 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 2: W1 gets a build job");
    assert_eq!(
        assignment_for_w1.job_id(),
        case.key(A).await,
        "after 2: build job from W1 request_job = build:A"
    );
    assert_eq!(
        waiting_state(&case, ep).await.1,
        None,
        "after 2: no waiting reason on evaluation(EP) right after W1's request_job"
    );
    let assignment_a = assignment_for_w1.assignment_id();
    assert_eq!(
        case.sb(A).await.blocking_deps,
        0,
        "after 2: sb(A).blocking_deps"
    );
    assert_eq!(
        case.assignments(&case.key(A).await)
            .await
            .iter()
            .map(|job| job.worker_id.clone())
            .collect::<Vec<_>>(),
        vec![W1.to_owned()],
        "after 2: exactly one pass of build:A to W1"
    );
    assert_eq!(
        waiting_state(&case, ep).await,
        (EvaluationStatus::Building, None),
        "after 2: evaluation(EP)"
    );
    let conn = case.db.connection();
    assert_eq!(
        get_trusted_content_variant_for_each_store_path_hash_for_project_shared_build_or_binary_cache(
            &conn,
            StorePathContentVariantReader::SharedBuild(
                case.sb(A).await.id,
                StorePathInputClosureHashes::default(),
            ),
            &[D_OUT.to_owned()],
        )
        .await
        .expect("execution of the build reader")
        .remove(D_OUT)
        .map(|row| row.hash),
        Some(D_OUT.to_owned()),
        "after 2: the reader for build:A -> the uploaded copy of D_OUT"
    );
    assert!(
        get_trusted_content_variant_for_each_store_path_hash_for_project_shared_build_or_binary_cache(
            &conn,
            StorePathContentVariantReader::Project(project),
            &[D_OUT.to_owned()],
        )
        .await
        .expect("The project reader ran.")
        .remove(D_OUT)
        .is_none(),
        "after 2: the reader for EP's project doesn't return a copy of D_OUT"
    );
    case.check("step 2").await;

    case.commit_nar(NarCommit {
        producer: case.make_worker_producer_for_evaluation_project(ep).await,
        ..with_references(output_nar(A, A_OUT), &[(D_OUT, "d")])
    })
    .await;
    case.complete(W1, &case.key(A).await, assignment_a, Vec::new(), 5)
        .await;
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Completed,
        "after 3: sb(A).status"
    );
    run_publish_pass_and_graph_consistency_check_until_settled(&case).await;
    let project_signing_cache_has_signature_row_for_store_path_hash = async |hash: &str| {
        case.db
            .signatures(hash)
            .await
            .iter()
            .filter(|row| row.cache == signing_cache_id)
            .map(|row| row.signature.is_some())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        (
            project_signing_cache_has_signature_row_for_store_path_hash(A_OUT).await,
            project_signing_cache_has_signature_row_for_store_path_hash(D_OUT).await,
        ),
        (vec![true], Vec::new()),
        "after 3: the cache of EP's project has a signature row for A_OUT and D_OUT that A_OUT references has no row there."
    );
    assert!(
        get_content_variants_served_by_binary_cache_for_store_path_hashes(
            &conn,
            signing_cache_id,
            &[D_OUT.to_owned()],
        )
        .await
        .expect("served copies are readable")
        .remove(D_OUT)
        .is_none(),
        "after 3: The cache for EP's project can't provide either the narinfo or the NAR for D_OUT"
    );
    assert!(
        get_trusted_content_variant_for_each_store_path_hash_for_project_shared_build_or_binary_cache(
            &conn,
            StorePathContentVariantReader::Cache(signing_cache_id),
            &[D_OUT.to_owned()],
        )
        .await
        .expect("execution of the cache reader")
        .remove(D_OUT)
        .is_none(),
        "after 3: outside reader of EP's project cache doesn't get a copy of D_OUT"
    );
    case.check("step 3").await;

    case.finish().await;
}

#[tokio::test]
async fn unread_cache_waiting_reason_is_replaced_by_waiting_refresh() {
    let ep = EvaluationId::now_v7();
    let case = SchedulerCase::start(
        shape()
            .evaluation(ep)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(D)
            .inputs_recorded()
            .probed()
            .job()
            .output(D_OUT)
            .derivation(A)
            .inputs_recorded()
            .probed()
            .drv_cached()
            .entry_point(&attr_of(A))
            .job()
            .output(A_OUT)
            .depends_on(D),
    )
    .await;
    let removed_kind = serde_json::json!({
        "kind": "unread_cache",
        "waiting_build_count_on_dependency_in_unread_cache": 1,
    });
    gradient_entity::evaluation::Entity::update_many()
        .col_expr(
            gradient_entity::evaluation::Column::Status,
            sea_orm::sea_query::Expr::value(EvaluationStatus::Waiting),
        )
        .col_expr(
            gradient_entity::evaluation::Column::WaitingReason,
            sea_orm::sea_query::Expr::value(removed_kind.clone()),
        )
        .filter(gradient_entity::evaluation::Column::Id.eq(ep))
        .exec(&case.db.connection())
        .await
        .expect("The refresh replaced the stored waiting reason.");
    case.connect(W1, w_all()).await;

    case.refresh_waiting_state().await;
    let stored = case.evaluation(ep).await;
    assert_eq!(
        stored.status,
        EvaluationStatus::Waiting,
        "after 1: evaluation(EP).status"
    );
    let stored = stored
        .waiting_reason
        .expect("after 1: evaluation(EP) saved the waiting reason");
    assert_ne!(stored, removed_kind, "after 1: removed kind overwritten");
    assert!(
        WaitingReason::from_json(&stored).is_some(),
        "after 1: the stored reason {stored} decodes"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn q21_a_queued_evaluation_whose_caches_are_all_full_waits_instead_of_dispatching() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).full()).await;
    case.connect(W1, w_all()).await;

    case.assign_queued_evals().await;
    assert!(
        !case.pending(&eval_key(e1)).await,
        "after 1: pending(eval:E1)"
    );
    assert_eq!(
        waiting_state(&case, e1).await,
        (
            EvaluationStatus::Waiting,
            Some(WaitingReason::CacheStorageFull)
        ),
        "after 1: evaluation(E1)"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn waiting_refresh_failure_still_refreshes_dispatches_and_aborts_later_evaluations() {
    use sea_orm::ConnectionTrait;

    let (ex, ey, ez) = (
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
    );
    let unmet = WaitingReason::workers(
        vec![UnmetRequirement {
            architecture: ARM.into(),
            required_features: Vec::new(),
            build_count: 1,
        }],
        1,
        vec![X86.into()],
    )
    .to_json();
    let case = SchedulerCase::start(
        shape()
            .evalq(ex)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(WaitingReason::NoCache.to_json())
            .one(ey, A, A_OUT)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(WaitingReason::graph_stuck(1).to_json())
            .one(ez, B, B_OUT)
            .system(ARM)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(unmet),
    )
    .await;
    case.connect(W1, w_all()).await;
    case.backdate_evaluation(ez, ago(301)).await;

    let db = case.db.connection();
    db.execute_unprepared(&format!(
        "CREATE FUNCTION fail_evaluation_x_status_change() RETURNS trigger \
         LANGUAGE plpgsql AS $$ BEGIN \
         IF NEW.id = '{ex}' AND NEW.status IS DISTINCT FROM OLD.status THEN \
         RAISE EXCEPTION 'refused'; END IF; RETURN NEW; END $$; \
         CREATE TRIGGER fail_evaluation_x_status_change BEFORE UPDATE ON evaluation \
         FOR EACH ROW EXECUTE FUNCTION fail_evaluation_x_status_change();"
    ))
    .await
    .expect("the trigger installs");

    case.build_timer_pass(true).await;
    assert_eq!(
        case.evaluation(ex).await.status,
        EvaluationStatus::Waiting,
        "after 1: status of evaluation(EX) did not change"
    );
    assert_eq!(
        waiting_state(&case, ey).await,
        (EvaluationStatus::Building, None),
        "after 1: the same pass refreshes evaluation(EY)"
    );
    assert_eq!(
        case.evaluation(ez).await.status,
        EvaluationStatus::Aborted,
        "after 1: evaluation(EZ) no worker can build is aborted in the same pass"
    );
    let assignment_for_w1 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 acquired a build job");
    assert_eq!(
        assignment_for_w1.job_id(),
        case.key(A).await,
        "after 1: build:A of EY is the build job from the request_job of W1"
    );

    db.execute_unprepared(
        "DROP TRIGGER fail_evaluation_x_status_change ON evaluation; \
         DROP FUNCTION fail_evaluation_x_status_change();",
    )
    .await
    .expect("the trigger drops");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn row_lock_wait_timeout_does_not_stop_pass_from_refreshing_and_dispatching_later_evaluation()
{
    use sea_orm::{ConnectionTrait, TransactionTrait};
    use std::time::{Duration, Instant};

    let (ex, ey) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(
        shape()
            .evalq(ex)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(WaitingReason::NoCache.to_json())
            .one(ey, A, A_OUT)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(WaitingReason::graph_stuck(1).to_json()),
    )
    .await;
    case.connect(W1, w_all()).await;

    let evaluation_ex_row_lock_transaction = case
        .db
        .connection()
        .begin()
        .await
        .expect("start transaction for row lock");
    evaluation_ex_row_lock_transaction
        .execute_unprepared(&format!(
            "SELECT 1 FROM evaluation WHERE id = '{ex}' FOR NO KEY UPDATE"
        ))
        .await
        .expect("Lock the row for evaluation(EX).");

    let started = Instant::now();
    let pass = tokio::time::timeout(Duration::from_secs(20), case.build_timer_pass(true)).await;
    let elapsed = started.elapsed();
    if pass.is_err() {
        evaluation_ex_row_lock_transaction
            .rollback()
            .await
            .expect("row lock released");
        panic!(
            "after 1: the build assign pass did not finish within 20 s while another transaction held the lock on the evaluation(EX) row."
        );
    }
    assert!(
        elapsed < Duration::from_secs(15),
        "after 1: build assign pass done within 15 s, elapsed {elapsed:?}"
    );
    assert_eq!(
        case.evaluation(ex).await.status,
        EvaluationStatus::Waiting,
        "after 1: status of evaluation(EX) did not change"
    );
    assert_eq!(
        waiting_state(&case, ey).await,
        (EvaluationStatus::Building, None),
        "after 1: the same pass refreshes evaluation(EY)"
    );
    let assignment_for_w1 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 acquired a build job");
    assert_eq!(
        assignment_for_w1.job_id(),
        case.key(A).await,
        "after 1: build:A of EY is the build job from the request_job of W1"
    );

    evaluation_ex_row_lock_transaction
        .rollback()
        .await
        .expect("row lock released");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn test_refresh_locked_counter_delta_timeout_assign_pass_dispatches() {
    use sea_orm::{ConnectionTrait, TransactionTrait};
    use std::time::{Duration, Instant};

    let (ex, ey) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(
        shape()
            .evalq(ex)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(WaitingReason::NoCache.to_json())
            .one(ey, A, A_OUT)
            .evaluation_status(EvaluationStatus::Building),
    )
    .await;
    case.connect(W1, w_all()).await;

    let db = case.db.connection();
    db.execute_unprepared(&format!(
        "INSERT INTO evaluation_shared_build_delta \
         (evaluation, named, active, failed, queued, building) \
         VALUES ('{ex}', 0, 0, 0, 0, 0)"
    ))
    .await
    .expect("Insert counter delta row for evaluation(EX)");
    let evaluation_ex_counter_delta_row_lock_transaction =
        db.begin().await.expect("start transaction for row lock");
    evaluation_ex_counter_delta_row_lock_transaction
        .execute_unprepared(&format!(
            "SELECT 1 FROM evaluation_shared_build_delta WHERE evaluation = '{ex}' FOR UPDATE"
        ))
        .await
        .expect("Lock counter delta row for evaluation(EX)");

    let started = Instant::now();
    let pass = tokio::time::timeout(Duration::from_secs(20), case.build_timer_pass(true)).await;
    let elapsed = started.elapsed();
    if pass.is_err() {
        evaluation_ex_counter_delta_row_lock_transaction
            .rollback()
            .await
            .expect("row lock released");
        panic!(
            "after 1: the build assign pass did not finish within 20 s. The fold of the counter deltas waited on a row lock for that whole time."
        );
    }
    assert!(
        elapsed < Duration::from_secs(15),
        "after 1: build assign pass done within 15 s, elapsed {elapsed:?}"
    );
    let assignment_for_w1 = case
        .request_job(W1, JobKind::Build)
        .await
        .expect("after 1: W1 gets a build job even though the waiting refresh failed.");
    assert_eq!(
        assignment_for_w1.job_id(),
        case.key(A).await,
        "after 1: build:A of EY is the build job from the request_job of W1"
    );

    evaluation_ex_counter_delta_row_lock_transaction
        .rollback()
        .await
        .expect("row lock released");
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn failed_waiting_refresh_logs_every_cause_without_logins() {
    let e = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().chain(e)).await;
    case.db
        .execute(&format!(
            "INSERT INTO evaluation_shared_build_delta \
             (evaluation, named, active, failed, queued, building) \
             VALUES ('{e}', 0, 0, 0, 0, 0); \
             CREATE FUNCTION refuse_fold() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             RAISE EXCEPTION 'no fold for https://user:hidden@example.invalid/repo'; END $$; \
             CREATE TRIGGER refuse_fold BEFORE DELETE ON evaluation_shared_build_delta \
             FOR EACH ROW EXECUTE FUNCTION refuse_fold()"
        ))
        .await;
    let events = crate::waiting_state::tests::TestLogEventRecorder::default();
    let subscriber = tracing::subscriber::set_default(events.clone());

    case.build_timer_pass(false).await;

    drop(subscriber);
    let logged = events.fields(
        tracing::Level::ERROR,
        "refresh_waiting_state in dispatch loop failed",
    );
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(
        logged[0].contains("fold evaluation shared build deltas")
            && logged[0].contains("no fold for https://"),
        "{logged:?}"
    );
    assert!(!logged[0].contains("hidden"), "{logged:?}");
    case.db
        .execute("DROP TRIGGER refuse_fold ON evaluation_shared_build_delta")
        .await;
    case.finish().await;
}

gradient_db::sql! {
    READ_STATEMENT_AND_LOCK_TIMEOUT_SETTINGS_QUERY = "SELECT current_setting('statement_timeout') AS statement_timeout, \
                 current_setting('lock_timeout') AS lock_timeout",
        params = [];
}

#[tokio::test]
async fn waiting_refresh_pool_connections_carry_statement_and_lock_timeouts() {
    use sea_orm::ConnectionTrait;

    async fn limits(db: &gradient_db::WorkerDb) -> (String, String) {
        let row = db
            .query_one_raw(READ_STATEMENT_AND_LOCK_TIMEOUT_SETTINGS_QUERY.stmt())
            .await
            .expect("read settings")
            .expect("settings query to return one row");
        (
            row.try_get("", "statement_timeout")
                .expect("reading statement_timeout"),
            row.try_get("", "lock_timeout")
                .expect("Reading lock_timeout"),
        )
    }

    let case = SchedulerCase::start(shape()).await;
    case.build_timer_pass(true).await;

    assert_eq!(
        limits(&case.scheduler.waiting_refresh_database_pool.worker_db).await,
        ("5s".to_owned(), "2s".to_owned()),
        "after 1: connections in the pool for the waiting refresh keep the time limits"
    );
    assert_eq!(
        limits(&case.scheduler.db.worker_db).await,
        ("0".to_owned(), "0".to_owned()),
        "after 1: shared pool connections keep the server defaults"
    );

    case.finish().await;
}

#[tokio::test]
async fn waiting_refresh_pass_that_uses_up_time_limit_skips_remaining_evaluations_and_next_pass_refreshes_skipped_first()
 {
    use sea_orm::{ConnectionTrait, TransactionTrait};
    use std::time::Duration;

    let (ex, ez, ey) = (
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
    );
    let case = SchedulerCase::start(
        shape()
            .evalq(ex)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(WaitingReason::NoCache.to_json())
            .evalq(ez)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(WaitingReason::Draining.to_json())
            .one(ey, A, A_OUT)
            .evaluation_status(EvaluationStatus::Building),
    )
    .await;
    case.connect(W1, w_all()).await;
    case.scheduler
        .waiting_refresh_state_between_passes
        .lock()
        .budget = Duration::from_secs(1);

    let evaluation_ex_row_lock_transaction = case
        .db
        .connection()
        .begin()
        .await
        .expect("start transaction for row lock");
    evaluation_ex_row_lock_transaction
        .execute_unprepared(&format!(
            "SELECT 1 FROM evaluation WHERE id = '{ex}' FOR NO KEY UPDATE"
        ))
        .await
        .expect("Lock the row for evaluation(EX).");

    for step in 1..=2 {
        let pass = tokio::time::timeout(Duration::from_secs(20), case.build_timer_pass(true)).await;
        if pass.is_err() {
            evaluation_ex_row_lock_transaction
                .rollback()
                .await
                .expect("row lock released");
            panic!("after {step}: the build assign pass did not finish within 20 s");
        }
        if step == 1 {
            assert_eq!(
                waiting_state(&case, ez).await,
                (EvaluationStatus::Waiting, Some(WaitingReason::Draining)),
                "after 1: evaluation(EZ) is skipped because the refresh of evaluation(EX) used up the budget"
            );
            let assignment_for_w1 = case
                .request_job(W1, JobKind::Build)
                .await
                .expect("after 1: W1 gets a build job even though refresh stopped early.");
            assert_eq!(
                assignment_for_w1.job_id(),
                case.key(A).await,
                "after 1: build:A of EY is the build job from the request_job of W1"
            );
        }
    }
    assert_ne!(
        waiting_state(&case, ez).await,
        (EvaluationStatus::Waiting, Some(WaitingReason::Draining)),
        "after 2: pass 2 did the first refresh of evaluation(EZ), before any other evaluation. Pass 1 skipped that refresh."
    );

    evaluation_ex_row_lock_transaction
        .rollback()
        .await
        .expect("row lock released");
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn unstick_after_waiting_refresh_budget_keeps_waiting_reason() {
    use sea_orm::{ConnectionTrait, TransactionTrait};
    use std::time::Duration;

    let (ez, ey) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(
        shape()
            .evaluation(ez)
            .evaluation_status(EvaluationStatus::Waiting)
            .waiting_reason(WaitingReason::workers(Vec::new(), 1, vec![X86.into()]).to_json())
            .derivation(A)
            .inputs_recorded()
            .probed()
            .entry_point(&attr_of(A))
            .job()
            .output(A_OUT)
            .one(ey, B, B_OUT)
            .evaluation_status(EvaluationStatus::Building),
    )
    .await;
    case.connect(W1, w_all()).await;
    case.resync_startable_set().await;

    case.scheduler
        .waiting_refresh_state_between_passes
        .lock()
        .budget = Duration::from_millis(300);
    let derivation_feature_lock_transaction = case
        .db
        .connection()
        .begin()
        .await
        .expect("start transaction to lock the table");
    derivation_feature_lock_transaction
        .execute_unprepared("LOCK TABLE derivation_feature IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("derivation_feature table has a lock");
    let release = case.shutdown.spawn(async move {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        derivation_feature_lock_transaction
            .rollback()
            .await
            .expect("table lock released");
    });

    let pass = tokio::time::timeout(Duration::from_secs(20), case.refresh_waiting_state()).await;
    release
        .await
        .expect("task to release the table lock finished");
    assert!(
        pass.is_ok(),
        "after 1: waiting refresh must end within 20 seconds"
    );
    let (status, reason) = waiting_state(&case, ez).await;
    assert!(
        status == EvaluationStatus::Waiting
            && matches!(&reason, Some(WaitingReason::Workers { unmet, .. }) if unmet.is_empty()),
        "after 1: waiting reason of evaluation(EZ) is 'workers', with nothing unmet and no graph stuck: {status:?} {reason:?}"
    );
    let assignment_for_w1 = case.request_job(W1, JobKind::Build).await.expect(
        "after 1: W1 got a build job although the scheduler put unstick off to the next pass",
    );
    assert_eq!(
        assignment_for_w1.job_id(),
        case.key(B).await,
        "after 1: the build job that request_job of W1 returns is build:B of EY"
    );
    case.check("step 1").await;

    case.scheduler
        .waiting_refresh_state_between_passes
        .lock()
        .budget = crate::loops::WAITING_REFRESH_TIME_BUDGET;
    case.build_timer_pass(true).await;
    assert_eq!(
        waiting_state(&case, ez).await,
        (
            EvaluationStatus::Waiting,
            Some(WaitingReason::graph_stuck(1)),
        ),
        "after 2: evaluation(EZ) got unstuck in a pass with budget left"
    );
    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Created,
        "after 2: sb(A).status"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn q26_an_evaluation_whose_worker_left_after_its_end_records_every_batch() {
    use sea_orm::{ConnectionTrait, TransactionTrait};
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let assignment = case.assignments(&key).await[0].id;
    let (first, second) = (drv_file(A, A_OUT), drv_file(B, B_OUT));
    let (first, second) = (
        with_inline_bytes(&first, &first.text),
        with_inline_bytes(&second, &second.text),
    );
    case.eval_result(&key, vec![first.clone()]).await.unwrap();

    let record_pause = case
        .db
        .connection()
        .begin()
        .await
        .expect("start transaction to pause the record");
    record_pause
        .execute_unprepared("LOCK TABLE derivation IN SHARE MODE")
        .await
        .expect("derivation table has a lock");
    let second_recorded = std::sync::atomic::AtomicBool::new(false);
    let second_batch = async {
        let recorded = case.eval_result(&key, vec![second.clone()]).await;
        second_recorded.store(true, std::sync::atomic::Ordering::SeqCst);
        recorded
    };
    let worker_leaves = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        case.scheduler
            .release_worker_slot(W1, &key, assignment, true)
            .await;
        case.disconnect(W1).await;
        case.refresh_waiting_state().await;
        let state = waiting_state(&case, e1).await;
        let paused = !second_recorded.load(std::sync::atomic::Ordering::SeqCst);
        record_pause.rollback().await.expect("table lock released");
        (state, paused)
    };
    let (recorded, (state, paused)) = tokio::join!(second_batch, worker_leaves);
    recorded.unwrap();
    assert!(paused, "after 1: the second batch waited for the record");
    assert_eq!(
        state,
        (EvaluationStatus::EvaluatingDerivation, None),
        "after 1: the evaluation is not parked while its batches are recorded"
    );
    case.check("step 1").await;

    case.complete(W1, &key, assignment, Vec::new(), 5).await;
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Building,
        "after 2: evaluation(E1).status"
    );
    for reported in [&first, &second] {
        let (base, _) = base_and_hash(reported);
        assert_eq!(
            case.sb(&base).await.status,
            BuildStatus::Queued,
            "after 2: sb({base}).status"
        );
    }
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn q29_reports_applied_past_the_hold_keep_the_dispatch_and_evaluation() {
    use sea_orm::{ConnectionTrait, TransactionTrait};
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start_with(shape().evalq(e1).worker_registration(W1), |c| {
        c.proto.assignment_reclaim_grace_secs = 1
    })
    .await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let assignment = case.assignments(&key).await[0].id;
    let (first, second) = (drv_file(A, A_OUT), drv_file(B, B_OUT));
    let (first, second) = (
        with_inline_bytes(&first, &first.text),
        with_inline_bytes(&second, &second.text),
    );
    case.eval_result(&key, vec![first]).await.unwrap();
    let unapplied_reports = tokio::sync::watch::Sender::new(1_usize);
    case.scheduler
        .set_unapplied_report_count_receiver(W1, unapplied_reports.subscribe());

    let record_pause = case
        .db
        .connection()
        .begin()
        .await
        .expect("start transaction to pause the record");
    record_pause
        .execute_unprepared("LOCK TABLE derivation IN SHARE MODE")
        .await
        .expect("derivation table has a lock");
    let second_batch = case.eval_result(&key, vec![second]);
    let worker_leaves = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        case.scheduler
            .release_worker_slot(W1, &key, assignment, true)
            .await;
        case.disconnect(W1).await;
        let mut seen = Vec::new();
        for _ in 0..2 {
            tokio::time::sleep(Duration::from_millis(1400)).await;
            case.run_closed_worker_job_pass().await;
            case.requeue_unreclaimed_after(Duration::ZERO).await;
            case.refresh_waiting_state().await;
            seen.push((
                waiting_state(&case, e1).await,
                case.assignments(&key).await[0].outcome,
            ));
        }
        record_pause.rollback().await.expect("table lock released");
        seen
    };
    let (recorded, seen) = tokio::join!(second_batch, worker_leaves);
    recorded.unwrap();
    assert_eq!(
        seen,
        vec![((EvaluationStatus::EvaluatingDerivation, None), None); 2],
        "after 1: each sweep keeps the dispatch open and the evaluation evaluating"
    );

    case.complete(W1, &key, assignment, Vec::new(), 5).await;
    unapplied_reports.send_replace(0);
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Building,
        "after 2: evaluation(E1).status"
    );
    assert_eq!(
        case.assignments(&key).await[0].outcome,
        Some(DispatchedJobOutcome::Completed),
        "after 2: dj(eval:E1).outcome"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn evaluation_with_unsaved_reports_of_a_disconnected_worker_is_queued_again() {
    for worker_returns in [true, false] {
        let e1 = EvaluationId::now_v7();
        let case = SchedulerCase::start(shape().evalq(e1)).await;
        case.connect_reclaiming(W1, w_all()).await;
        let key = evaluating_derivations_on(&case, W1, e1).await;
        let assignment = case.assignments(&key).await[0].id;
        case.scheduler
            .release_worker_slot(W1, &key, assignment, true)
            .await;
        case.disconnect(W1).await;
        assert_eq!(case.active(&key).await.as_deref(), Some(W1));

        case.scheduler.apply_job_not_ended(W1, &key).await;

        assert_eq!(case.active(&key).await, None, "{worker_returns}");
        assert!(case.tracked(&key).await, "{worker_returns}");
        if worker_returns {
            case.connect_reclaiming(W1, w_all()).await;
            let reclaimed = case.reclaim(W1, &[assignment]).await;
            assert_eq!(reclaimed.unknown, vec![]);
            assert_eq!(case.active(&key).await.as_deref(), Some(W1));
        } else {
            case.requeue_unreclaimed_after(Duration::from_secs(600))
                .await;
            assert_eq!(
                case.assignments(&key).await[0].outcome,
                Some(DispatchedJobOutcome::Abandoned)
            );
            assert!(case.pending(&key).await);
        }
        case.finish().await;
    }
}

#[tokio::test]
async fn q30_worker_leaves_lifetime_reports_still_applying() {
    use sea_orm::{ConnectionTrait, TransactionTrait};
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start_with(shape().evalq(e1).worker_registration(W1), |c| {
        c.proto.assignment_reclaim_grace_secs = 60
    })
    .await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let assignment = case.assignments(&key).await[0].id;
    let (first, second) = (drv_file(A, A_OUT), drv_file(B, B_OUT));
    let (first, second) = (
        with_inline_bytes(&first, &first.text),
        with_inline_bytes(&second, &second.text),
    );
    case.eval_result(&key, vec![first]).await.unwrap();
    case.scheduler
        .update_worker_metrics(
            W1,
            crate::actor::WorkerMetrics {
                cpu_usage_pct: 0.0,
                ram_free_mb: 1024,
                disk_speed_mbps: None,
                upload_speed_mbps: None,
                download_speed_mbps: None,
                build_peak_ram_mb: None,
                running_build_cpu_ram_samples: None,
                disk_space: None,
                exits_at: Some(std::time::Instant::now() - Duration::from_secs(1)),
                exec: None,
            },
        )
        .await;
    let unapplied_reports = tokio::sync::watch::Sender::new(1_usize);
    case.scheduler
        .set_unapplied_report_count_receiver(W1, unapplied_reports.subscribe());

    let record_pause = case
        .db
        .connection()
        .begin()
        .await
        .expect("start transaction to pause the record");
    record_pause
        .execute_unprepared("LOCK TABLE derivation IN SHARE MODE")
        .await
        .expect("derivation table has a lock");
    let second_recorded = std::sync::atomic::AtomicBool::new(false);
    let second_batch = async {
        let recorded = case.eval_result(&key, vec![second]).await;
        second_recorded.store(true, std::sync::atomic::Ordering::SeqCst);
        recorded
    };
    let worker_leaves = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        case.scheduler
            .release_worker_slot(W1, &key, assignment, true)
            .await;
        case.disconnect(W1).await;
        case.run_closed_worker_job_pass().await;
        case.requeue_unreclaimed_after(Duration::ZERO).await;
        case.refresh_waiting_state().await;
        let seen = (
            waiting_state(&case, e1).await,
            case.assignments(&key).await[0].outcome,
            !second_recorded.load(std::sync::atomic::Ordering::SeqCst),
        );
        record_pause.rollback().await.expect("table lock released");
        seen
    };
    let (recorded, (state, outcome, paused)) = tokio::join!(second_batch, worker_leaves);
    recorded.unwrap();
    assert!(paused, "after 1: the second batch waited for the record");
    assert_eq!(
        (state, outcome),
        ((EvaluationStatus::EvaluatingDerivation, None), None),
        "after 1: immediate sweep keeps the dispatch open and evaluation evaluating when lifetime ended"
    );

    case.complete(W1, &key, assignment, Vec::new(), 5).await;
    unapplied_reports.send_replace(0);
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Building,
        "after 2: evaluation(E1).status"
    );
    assert_eq!(
        case.assignments(&key).await[0].outcome,
        Some(DispatchedJobOutcome::Completed),
        "after 2: dj(eval:E1).outcome"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn q31_disconnect_during_apply_zero_grace() {
    use sea_orm::{ConnectionTrait, TransactionTrait};
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start_with(shape().evalq(e1).worker_registration(W1), |c| {
        c.proto.assignment_reclaim_grace_secs = 0
    })
    .await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let assignment = case.assignments(&key).await[0].id;
    let (first, second) = (drv_file(A, A_OUT), drv_file(B, B_OUT));
    let (first, second) = (
        with_inline_bytes(&first, &first.text),
        with_inline_bytes(&second, &second.text),
    );
    case.eval_result(&key, vec![first]).await.unwrap();
    let unapplied_reports = tokio::sync::watch::Sender::new(1_usize);
    case.scheduler
        .set_unapplied_report_count_receiver(W1, unapplied_reports.subscribe());

    let record_pause = case
        .db
        .connection()
        .begin()
        .await
        .expect("start transaction to pause the record");
    record_pause
        .execute_unprepared("LOCK TABLE derivation IN SHARE MODE")
        .await
        .expect("derivation table has a lock");
    let second_recorded = std::sync::atomic::AtomicBool::new(false);
    let second_batch = async {
        let recorded = case.eval_result(&key, vec![second]).await;
        second_recorded.store(true, std::sync::atomic::Ordering::SeqCst);
        recorded
    };
    let worker_leaves = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        case.scheduler
            .release_worker_slot(W1, &key, assignment, true)
            .await;
        case.disconnect(W1).await;
        case.run_closed_worker_job_pass().await;
        case.requeue_unreclaimed_after(Duration::ZERO).await;
        case.refresh_waiting_state().await;
        let seen = (
            waiting_state(&case, e1).await,
            case.assignments(&key).await[0].outcome,
            !second_recorded.load(std::sync::atomic::Ordering::SeqCst),
        );
        record_pause.rollback().await.expect("table lock released");
        seen
    };
    let (recorded, (state, outcome, paused)) = tokio::join!(second_batch, worker_leaves);
    recorded.unwrap();
    assert!(paused, "after 1: the second batch waited for the record");
    assert_eq!(
        (state, outcome),
        ((EvaluationStatus::EvaluatingDerivation, None), None),
        "after 1: sweep with zero reclaim grace keeps the dispatch open and evaluation evaluating"
    );

    case.complete(W1, &key, assignment, Vec::new(), 5).await;
    unapplied_reports.send_replace(0);
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Building,
        "after 2: evaluation(E1).status"
    );
    assert_eq!(
        case.assignments(&key).await[0].outcome,
        Some(DispatchedJobOutcome::Completed),
        "after 2: dj(eval:E1).outcome"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn worker_reconnect_during_recording() {
    use sea_orm::{ConnectionTrait, TransactionTrait};
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start_with(shape().evalq(e1).worker_registration(W1), |c| {
        c.proto.assignment_reclaim_grace_secs = 60
    })
    .await;
    case.connect_reclaiming(W1, w_all()).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let assignment = case.assignments(&key).await[0].id;
    let (first, second) = (drv_file(A, A_OUT), drv_file(B, B_OUT));
    let (first, second) = (
        with_inline_bytes(&first, &first.text),
        with_inline_bytes(&second, &second.text),
    );
    case.eval_result(&key, vec![first.clone()]).await.unwrap();
    let unapplied_reports = tokio::sync::watch::Sender::new(1_usize);
    case.scheduler
        .set_unapplied_report_count_receiver(W1, unapplied_reports.subscribe());

    let record_pause = case
        .db
        .connection()
        .begin()
        .await
        .expect("start transaction to pause the record");
    record_pause
        .execute_unprepared("LOCK TABLE derivation IN SHARE MODE")
        .await
        .expect("derivation table has a lock");
    let second_recorded = std::sync::atomic::AtomicBool::new(false);
    let second_batch = async {
        let recorded = case.eval_result(&key, vec![second.clone()]).await;
        second_recorded.store(true, std::sync::atomic::Ordering::SeqCst);
        recorded
    };
    let worker_reconnects = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        case.scheduler
            .release_worker_slot(W1, &key, assignment, true)
            .await;
        case.disconnect(W1).await;
        case.connect_reclaiming(W1, w_all()).await;
        let reclaimed = case.reclaim(W1, &[]).await;
        case.refresh_waiting_state().await;
        let seen = (
            waiting_state(&case, e1).await,
            case.assignments(&key).await[0].outcome,
            reclaimed.reattached.len(),
            !second_recorded.load(std::sync::atomic::Ordering::SeqCst),
        );
        record_pause.rollback().await.expect("table lock released");
        seen
    };
    let (recorded, (state, outcome, reattached_count, paused)) =
        tokio::join!(second_batch, worker_reconnects);
    recorded.unwrap();
    assert!(paused, "after 1: the second batch waited for the record");
    assert_eq!(
        reattached_count, 0,
        "after 1: worker does not reclaim a finished job"
    );
    assert_eq!(
        (state, outcome),
        ((EvaluationStatus::EvaluatingDerivation, None), None),
        "after 1: reconnecting worker keeps the finished eval dispatch open and evaluation evaluating"
    );

    case.complete(W1, &key, assignment, Vec::new(), 5).await;
    unapplied_reports.send_replace(0);
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Building,
        "after 2: evaluation(E1).status"
    );
    for reported in [&first, &second] {
        let (base, _) = base_and_hash(reported);
        assert_eq!(
            case.sb(&base).await.status,
            BuildStatus::Queued,
            "after 2: sb({base}).status"
        );
    }
    assert_eq!(
        case.assignments(&key)
            .await
            .into_iter()
            .map(|row| (row.id, row.outcome))
            .collect::<Vec<_>>(),
        vec![(assignment, Some(DispatchedJobOutcome::Completed))],
        "after 2: single completed dispatch row"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn q27_an_evaluation_with_a_completed_dispatch_is_not_parked() {
    use sea_orm::{ConnectionTrait, TransactionTrait};
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(
        shape()
            .evalq(e1)
            .worker_registration(W1)
            .evalq(e2)
            .worker_registration(W2),
    )
    .await;
    let key1 = evaluating_derivations_on(&case, W1, e1).await;
    let assignment1 = case.assignments(&key1).await[0].id;
    let key2 = evaluating_derivations_on(&case, W2, e2).await;
    let assignment2 = case.assignments(&key2).await[0].id;
    let (file1, file2) = (drv_file(A, A_OUT), drv_file(B, B_OUT));
    case.eval_result(&key1, vec![with_inline_bytes(&file1, &file1.text)])
        .await
        .unwrap();
    case.eval_result(&key2, vec![with_inline_bytes(&file2, &file2.text)])
        .await
        .unwrap();
    case.scheduler
        .release_worker_slot(W1, &key1, assignment1, true)
        .await;
    case.scheduler
        .release_worker_slot(W2, &key2, assignment2, true)
        .await;
    case.disconnect(W1).await;
    case.disconnect(W2).await;

    let repair_pause = case
        .db
        .connection()
        .begin()
        .await
        .expect("start transaction to pause the graph writer repair chunk");
    repair_pause
        .execute_unprepared("LOCK TABLE derivation_build IN SHARE MODE")
        .await
        .expect("derivation_build table has a lock");
    let e1_completed = std::sync::atomic::AtomicBool::new(false);
    let e2_completed = std::sync::atomic::AtomicBool::new(false);
    let complete_e2 = async {
        case.complete(W2, &key2, assignment2, Vec::new(), 5).await;
        e2_completed.store(true, std::sync::atomic::Ordering::SeqCst);
    };
    let complete_e1 = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        case.complete(W1, &key1, assignment1, Vec::new(), 5).await;
        e1_completed.store(true, std::sync::atomic::Ordering::SeqCst);
    };
    let waiting_pass = async {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let mut e1_outcome = None;
        for _ in 0..50 {
            e1_outcome = case.assignments(&key1).await[0].outcome;
            if e1_outcome.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        case.refresh_waiting_state().await;
        let seen = (
            e1_outcome,
            waiting_state(&case, e1).await,
            !e1_completed.load(std::sync::atomic::Ordering::SeqCst),
            !e2_completed.load(std::sync::atomic::Ordering::SeqCst),
        );
        repair_pause.rollback().await.expect("table lock released");
        seen
    };
    let ((), (), (e1_outcome, state, e1_queued, e2_paused)) =
        tokio::join!(complete_e2, complete_e1, waiting_pass);

    assert_eq!(
        e1_outcome,
        Some(DispatchedJobOutcome::Completed),
        "after 1: E1 dispatch row closed Completed before EvalStreamCompleted ran"
    );
    assert!(
        e2_paused,
        "after 1: E2 repair chunk was paused on derivation_build"
    );
    assert!(
        e1_queued,
        "after 1: E1 EvalStreamCompleted was queued behind E2"
    );
    assert_eq!(
        state,
        (EvaluationStatus::EvaluatingDerivation, None),
        "after 1: E1 stays EvaluatingDerivation while its EvalStreamCompleted waits behind E2"
    );

    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Building,
        "after 2: evaluation(E1).status"
    );
    assert_eq!(
        case.evaluation(e2).await.status,
        EvaluationStatus::Building,
        "after 2: evaluation(E2).status"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn q28_an_evaluation_held_for_its_leaving_worker_waits_only_after_the_hold() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start_with(shape().evalq(e1), |c| {
        c.proto.assignment_reclaim_grace_secs = 1
    })
    .await;
    case.connect_reclaiming(W1, w_all()).await;
    evaluating_derivations_on(&case, W1, e1).await;
    case.disconnect(W1).await;

    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (EvaluationStatus::EvaluatingDerivation, None),
        "after 1: the held evaluation is not parked"
    );
    case.check("step 1").await;

    case.requeue_unreclaimed_after(Duration::from_secs(2)).await;
    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (
            EvaluationStatus::Waiting,
            Some(WaitingReason::eval_workers(EvalCapability::Eval, 0)),
        ),
        "after 2: the evaluation waits for an eval worker"
    );
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn q28b_a_worker_that_returns_within_the_hold_reclaims_its_evaluation() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start_with(shape().evalq(e1), |c| {
        c.proto.assignment_reclaim_grace_secs = 1
    })
    .await;
    case.connect_reclaiming(W1, w_all()).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let assignment = case.assignments(&key).await[0].id;
    case.disconnect(W1).await;
    case.refresh_waiting_state().await;

    case.connect_reclaiming(W1, w_all()).await;
    let reclaimed = case.reclaim(W1, &[assignment]).await;
    assert_eq!(
        reclaimed
            .reattached
            .iter()
            .map(|job| (job.job_id.clone(), job.assignment_id))
            .collect::<Vec<_>>(),
        vec![(key.clone(), assignment)],
        "after 1: W1 reclaims the eval job"
    );
    case.refresh_waiting_state().await;
    assert_eq!(
        waiting_state(&case, e1).await,
        (EvaluationStatus::EvaluatingDerivation, None),
        "after 1: the evaluation keeps evaluating"
    );
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn eval_result_of_a_job_held_for_reclaim_is_applied() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start_with(shape().evalq(e1).worker_registration(W1), |c| {
        c.proto.assignment_reclaim_grace_secs = 60
    })
    .await;
    case.connect_reclaiming(W1, w_all()).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let assignment = case.assignments(&key).await[0].id;
    let (held, after_reclaim) = (drv_file(A, A_OUT), drv_file(B, B_OUT));
    let (held, after_reclaim) = (
        with_inline_bytes(&held, &held.text),
        with_inline_bytes(&after_reclaim, &after_reclaim.text),
    );
    case.disconnect(W1).await;
    case.scheduler
        .handle_eval_result(W1, &key, vec![held.clone()], Vec::new(), Vec::new())
        .await
        .unwrap();
    case.check("step 1").await;

    case.connect_reclaiming(W1, w_all()).await;
    let reclaimed = case.reclaim(W1, &[assignment]).await;
    assert_eq!(
        reclaimed.reattached.len(),
        1,
        "after 2: W1 reclaims the eval job"
    );
    case.eval_result(&key, vec![after_reclaim.clone()])
        .await
        .unwrap();
    case.complete(W1, &key, assignment, Vec::new(), 5).await;
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::Building,
        "after 2: evaluation(E1).status"
    );
    for reported in [&held, &after_reclaim] {
        let (base, _) = base_and_hash(reported);
        assert_eq!(
            case.sb(&base).await.status,
            BuildStatus::Queued,
            "after 2: sb({base}).status"
        );
    }
    case.check("step 2").await;

    case.finish().await;
}

#[tokio::test]
async fn completion_returns_before_comparison_log_and_timeout_warns_nothing() {
    const COMPARED: &str =
        "Compared the result of the evaluation with the previous evaluation of the task.";
    const NOT_COMPARED: &str = "evaluation not compared with the previous one";
    let (older, newer) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(
        shape()
            .evaluation(older)
            .evaluation_status(EvaluationStatus::Completed)
            .derivation(A)
            .entry_point(&attr_of(A))
            .evalq(newer)
            .same_task_as(older)
            .evaluation_option(|row| row.previous = Some(older))
            .worker_registration(W1),
    )
    .await;
    let key = evaluating_derivations_on(&case, W1, newer).await;
    let assignment = case.assignments(&key).await[0].id;
    let reported = drv_file(B, B_OUT);
    let reported = with_inline_bytes(&reported, &reported.text);
    case.eval_result(&key, vec![reported]).await.unwrap();
    let events = crate::waiting_state::tests::TestLogEventRecorder::default();
    let _subscriber = tracing::subscriber::set_default(events.clone());
    let wait_for_log = async |level, message: &str| {
        tokio::time::timeout(Duration::from_secs(20), async {
            while events.count(level, message) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the comparison of the evaluations ends")
    };

    case.scheduler
        .handle_job_completed(
            W1,
            &key,
            assignment,
            ReportedTimeline::received(Vec::new(), 0),
        )
        .await
        .unwrap();
    assert_eq!(events.count(tracing::Level::INFO, COMPARED), 0);
    wait_for_log(tracing::Level::INFO, COMPARED).await;
    let counts = events.fields(tracing::Level::INFO, COMPARED);
    assert!(
        counts[0].contains("entry_points=1 same_as_previous=0 previous_entry_points=1"),
        "{counts:?}"
    );

    let entry_point_lock = case.db.connection().begin().await.unwrap();
    entry_point_lock
        .execute_unprepared("LOCK TABLE entry_point IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    case.scheduler.spawn_evaluation_reuse_count_log(newer);
    wait_for_log(tracing::Level::DEBUG, NOT_COMPARED).await;
    entry_point_lock.rollback().await.unwrap();

    case.finish().await;
}

pub(super) async fn evaluating_derivations_on(
    case: &SchedulerCase,
    worker: &str,
    evaluation: EvaluationId,
) -> String {
    let key = eval_key(evaluation);
    case.evalrun(worker, evaluation).await;
    case.advance_evaluation(worker, &key, EvaluationStatus::EvaluatingDerivation)
        .await;
    key
}

pub(super) fn drv_file(path: &str, out: &str) -> DerivationFileFromReportedFacts {
    DerivationFileFromReportedFacts::from_reported_derivation_facts(&with_attr(
        with_output(drv(path, &[]), out),
        &attr_of(path),
    ))
}

pub(super) fn with_inline_bytes(
    file: &DerivationFileFromReportedFacts,
    bytes: &[u8],
) -> DiscoveredDerivation {
    DiscoveredDerivation {
        drv_bytes: Some(bytes.to_vec()),
        ..file.derivation.clone()
    }
}

fn base_and_hash(reported: &DiscoveredDerivation) -> (String, String) {
    let base = reported
        .drv_path
        .trim_start_matches("/nix/store/")
        .to_owned();
    let hash = base
        .split_once('-')
        .expect("a store path base")
        .0
        .to_owned();
    (base, hash)
}

#[tokio::test]
async fn an_inline_drv_batch_is_recorded_without_an_upload() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let file = drv_file(A, A_OUT);
    let reported = with_inline_bytes(&file, &file.text);
    let (base, hash) = base_and_hash(&reported);

    case.eval_result(&key, vec![reported]).await.unwrap();
    assert!(
        case.stored_drv_text(&hash).await.is_some(),
        "the drv file is stored"
    );
    assert!(
        case.cached_path(&hash).await.is_none(),
        "the drv file is no cache object"
    );
    case.upstream_probed(&[&base]).await;
    assert_eq!(case.sb(&base).await.status, BuildStatus::Queued);
    case.check("step 1").await;

    case.finish().await;
}

#[tokio::test]
async fn a_report_checked_ahead_changes_the_evaluation_only_at_its_save() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let (first, second) = (drv_file(A, A_OUT), drv_file(B, B_OUT));
    let (first, mismatching) = (
        with_inline_bytes(&first, &first.text),
        with_inline_bytes(&second, b"Derive([])"),
    );
    let (_, first_hash) = base_and_hash(&first);

    let mut checked = Vec::new();
    for report in [first, mismatching] {
        checked.push(
            case.scheduler
                .store_derivation_files(W1, &key, vec![report], Vec::new(), Vec::new())
                .await
                .unwrap()
                .expect("W1 runs the evaluation job"),
        );
    }
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::EvaluatingDerivation
    );
    assert!(case.stored_drv_text(&first_hash).await.is_none());

    let mismatching = checked.pop().unwrap();
    case.scheduler
        .save_checked_report(W1, &key, checked.pop().unwrap())
        .await
        .unwrap();
    assert!(case.stored_drv_text(&first_hash).await.is_some());
    assert_eq!(
        case.evaluation(e1).await.status,
        EvaluationStatus::EvaluatingDerivation
    );

    case.scheduler
        .save_checked_report(W1, &key, mismatching)
        .await
        .unwrap();
    assert_eq!(case.evaluation(e1).await.status, EvaluationStatus::Failed);

    case.finish().await;
}

async fn request_drvs(case: &SchedulerCase, evaluation: EvaluationId, bases: &[&str]) {
    let project = case.db.project_of(evaluation).await;
    let mapper = case.ctx.project_mapper(project).await.unwrap();
    let paths: Vec<String> = bases
        .iter()
        .map(|base| format!("/nix/store/{base}"))
        .collect();
    gradient_graph::write_drv_on_request(&case.graph, &case.ctx, &mapper, project, &paths)
        .await
        .expect("the request is answered");
}

#[tokio::test]
async fn a_requested_inline_drv_is_written_with_a_server_computed_store_path() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let file = drv_file(A, A_OUT);
    let reported = with_inline_bytes(&file, &file.text);
    let (base, hash) = base_and_hash(&reported);
    case.eval_result(&key, vec![reported]).await.unwrap();

    request_drvs(&case, e1, &[&base]).await;

    let stored = case
        .cached_path(&hash)
        .await
        .expect("the requested drv file is stored");
    assert!(stored.server_computed_store_path);
    assert!(stored.server_computed_hashes_and_sizes);
    assert!(
        case.ctx
            .storage
            .nar_storage
            .exists(&stored.nar_object_storage_key)
            .await
            .unwrap()
    );

    case.finish().await;
}

#[tokio::test]
async fn two_concurrent_requests_same_derivation_commit_once() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let file = drv_file(A, A_OUT);
    let reported = with_inline_bytes(&file, &file.text);
    let (base, hash) = base_and_hash(&reported);
    case.eval_result(&key, vec![reported]).await.unwrap();
    let mut events = case.ctx.events.subscribe();

    let project = case.db.project_of(e1).await;
    let mapper = case.ctx.project_mapper(project).await.unwrap();
    let paths = [format!("/nix/store/{base}")];
    let request =
        || gradient_graph::write_drv_on_request(&case.graph, &case.ctx, &mapper, project, &paths);
    let (first, second) = tokio::join!(request(), request());
    first.unwrap();
    second.unwrap();

    assert!(case.cached_path(&hash).await.is_some());
    let mut commits = 0;
    while let Ok(envelope) = events.try_recv() {
        commits += usize::from(matches!(
            envelope.event,
            gradient_types::events::Event::GraphNarCommitted(_)
        ));
    }
    assert_eq!(commits, 1);

    case.finish().await;
}

#[tokio::test]
async fn waiting_request_finishes_cancelled_derivation_write() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let file = drv_file(A, A_OUT);
    let reported = with_inline_bytes(&file, &file.text);
    let (base, hash) = base_and_hash(&reported);
    case.eval_result(&key, vec![reported]).await.unwrap();
    let commit_pause = case.db.connection().begin().await.unwrap();
    commit_pause
        .execute_unprepared("LOCK TABLE cached_path IN SHARE MODE")
        .await
        .unwrap();

    let requested = [base.as_str()];
    let cancelled = tokio::time::timeout(
        Duration::from_millis(500),
        request_drvs(&case, e1, &requested),
    );
    let waiting = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        request_drvs(&case, e1, &requested).await;
    };
    let resume_commits = async {
        tokio::time::sleep(Duration::from_millis(700)).await;
        commit_pause.rollback().await.unwrap();
    };
    let (cancelled, waiting, ()) = tokio::join!(
        cancelled,
        tokio::time::timeout(Duration::from_secs(20), waiting),
        resume_commits
    );

    assert!(cancelled.is_err());
    waiting.expect("the second request writes the file");
    assert!(case.cached_path(&hash).await.is_some());

    case.finish().await;
}

async fn replace_stored_drv_text(
    case: &SchedulerCase,
    hash: &str,
    change: impl Fn(Vec<u8>) -> Vec<u8>,
) {
    let text = case.stored_drv_text(hash).await;
    let changed = change(text.expect("the text is stored"));
    let hex: String = changed.iter().map(|byte| format!("{byte:02x}")).collect();
    case.db
        .execute(&format!(
            "UPDATE derivation_text SET compressed_drv = decode('{hex}', 'hex')"
        ))
        .await;
}

fn cut_off(text: Vec<u8>) -> Vec<u8> {
    text[..text.len() / 2].to_vec()
}

async fn fail_build_with_missing_drv(
    case: &SchedulerCase,
    worker: &str,
    base: &str,
    missing: &str,
) {
    case.build_kick_pass().await;
    let assignment = case
        .request_job(worker, JobKind::Build)
        .await
        .expect("the build is dispatched");
    let missing = failure(BuildFailureKind::InputsUnavailable)
        .error("the derivation file is missing")
        .missing(&[format!("/nix/store/{missing}")]);
    let key = case.key(base).await;
    assert_eq!(assignment.job_id(), key);
    case.fail(worker, &key, assignment.assignment_id(), missing)
        .await;
    assert_ne!(case.sb(base).await.status, BuildStatus::Building);
}

#[tokio::test]
async fn a_damaged_drv_text_is_replaced_by_the_next_valid_report() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let file = drv_file(A, A_OUT);
    let reported = with_inline_bytes(&file, &file.text);
    let (_, hash) = base_and_hash(&reported);
    case.eval_result(&key, vec![reported.clone()])
        .await
        .unwrap();
    let valid = case.stored_drv_text(&hash).await;
    replace_stored_drv_text(&case, &hash, cut_off).await;

    case.eval_result(&key, vec![reported]).await.unwrap();

    assert_eq!(case.stored_drv_text(&hash).await, valid);
    case.finish().await;
}

#[tokio::test]
async fn a_build_that_failed_on_a_damaged_drv_text_is_queued_by_the_next_report() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let file = drv_file(A, A_OUT);
    let reported = with_inline_bytes(&file, &file.text);
    let (base, hash) = base_and_hash(&reported);
    case.eval_result(&key, vec![reported.clone()])
        .await
        .unwrap();
    case.upstream_probed(&[&base]).await;
    assert_eq!(case.sb(&base).await.status, BuildStatus::Queued);
    replace_stored_drv_text(&case, &hash, cut_off).await;

    fail_build_with_missing_drv(&case, W1, &base, &base).await;

    assert!(case.stored_drv_text(&hash).await.is_none());
    assert!(
        case.graph
            .known_derivations(vec![hash.clone()])
            .await
            .unwrap()
            .is_empty(),
        "the worker sends the text again"
    );
    case.check("after the failure").await;

    case.eval_result(&key, vec![reported]).await.unwrap();
    case.backdate_shared_build(&base, gradient_types::now() - chrono::Duration::seconds(60))
        .await;
    case.requeue_transient_retries().await;

    assert!(case.stored_drv_text(&hash).await.is_some());
    assert_eq!(case.sb(&base).await.status, BuildStatus::Queued);
    case.check("after the new report").await;
    case.finish().await;
}

#[tokio::test]
async fn a_valid_drv_text_stays_when_a_worker_reports_the_file_missing() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let file = drv_file(A, A_OUT);
    let reported = with_inline_bytes(&file, &file.text);
    let (base, hash) = base_and_hash(&reported);
    case.eval_result(&key, vec![reported]).await.unwrap();
    case.upstream_probed(&[&base]).await;

    fail_build_with_missing_drv(&case, W1, &base, &base).await;

    assert!(case.stored_drv_text(&hash).await.is_some());
    assert_eq!(
        case.graph
            .known_derivations(vec![hash])
            .await
            .unwrap()
            .len(),
        1,
        "the derivation stays recorded"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_lost_old_object_is_replaced_from_a_valid_drv_text_after_a_failed_build() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let file = drv_file(A, A_OUT);
    let reported = with_inline_bytes(&file, &file.text);
    let (base, hash) = base_and_hash(&reported);
    case.upload_drv(&key, &file.derivation).await;
    case.eval_result(&key, vec![reported]).await.unwrap();
    case.db
        .execute("UPDATE cached_path SET server_computed_hashes_and_sizes = false")
        .await;
    let old = case.cached_path(&hash).await.expect("the old row exists");
    let nar_storage = &case.ctx.storage.nar_storage;
    nar_storage
        .delete(&old.nar_object_storage_key)
        .await
        .unwrap();
    case.upstream_probed(&[&base]).await;

    fail_build_with_missing_drv(&case, W1, &base, &base).await;

    assert!(case.cached_path(&hash).await.is_none(), "the old row goes");
    assert!(case.stored_drv_text(&hash).await.is_some());
    case.db
        .execute("UPDATE derivation_build SET updated_at = updated_at - interval '1 hour'")
        .await;
    case.requeue_transient_retries().await;
    case.build_kick_pass().await;
    assert!(
        case.request_job(W1, JobKind::Build).await.is_some(),
        "the build starts again"
    );
    request_drvs(&case, e1, &[&base]).await;
    let new = case
        .cached_path(&hash)
        .await
        .expect("the file is written again");
    assert!(
        nar_storage
            .exists(&new.nar_object_storage_key)
            .await
            .unwrap()
    );
    case.finish().await;
}

#[tokio::test]
async fn a_damaged_drv_text_is_never_written_for_a_request() {
    let damaged_texts: [fn(Vec<u8>) -> Vec<u8>; 3] = [
        cut_off,
        |mut text| {
            let middle = text.len() / 2;
            text[middle] ^= 0xff;
            text
        },
        |_| zstd::bulk::compress(&drv_file(B, B_OUT).text, 3).unwrap(),
    ];
    for damage in damaged_texts {
        let e1 = EvaluationId::now_v7();
        let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
        let key = evaluating_derivations_on(&case, W1, e1).await;
        let file = drv_file(A, A_OUT);
        let reported = with_inline_bytes(&file, &file.text);
        let (base, hash) = base_and_hash(&reported);
        case.eval_result(&key, vec![reported]).await.unwrap();
        replace_stored_drv_text(&case, &hash, damage).await;

        request_drvs(&case, e1, &[&base]).await;

        assert!(case.cached_path(&hash).await.is_none());
        case.finish().await;
    }
}

#[tokio::test]
async fn a_reported_drv_text_notes_the_caches_its_project_can_write_to() {
    for (subscription, writable) in [
        ("mode = 0, sign_outputs = false", 1),
        ("mode = 1, sign_outputs = false", 0),
        ("mode = 2", 1),
    ] {
        let e1 = EvaluationId::now_v7();
        let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
        case.db
            .execute(&format!("UPDATE project_cache SET {subscription}"))
            .await;
        let key = evaluating_derivations_on(&case, W1, e1).await;
        let file = drv_file(A, A_OUT);
        case.eval_result(&key, vec![with_inline_bytes(&file, &file.text)])
            .await
            .unwrap();

        assert_eq!(
            case.count(
                "SELECT count(*) FROM derivation_text_producer producer \
                 JOIN project_cache subscription \
                   ON producer.writable_cache_uuids = ARRAY[subscription.cache]"
            )
            .await,
            writable,
            "{subscription}"
        );
        case.finish().await;
    }
}

#[tokio::test]
async fn a_drv_text_withdrawn_from_a_cache_is_unreadable_for_projects_that_read_only_this_cache() {
    for withdrawn in [false, true] {
        let [e1, e2, e3] = std::array::from_fn(|_| EvaluationId::now_v7());
        let (shared, kept) = (CacheId::now_v7(), CacheId::now_v7());
        let case = SchedulerCase::start_with(
            shape()
                .evalq(e1)
                .worker_registration(W1)
                .into_cache(shared)
                .into_cache(kept)
                .evalq(e2)
                .worker_registration(W2)
                .into_cache(shared)
                .evalq(e3)
                .into_cache(kept)
                .projects_isolated(true),
            |config| config.trust.isolate_projects = true,
        )
        .await;
        let file = drv_file(A, A_OUT);
        let reported = with_inline_bytes(&file, &file.text);
        let (base, hash) = base_and_hash(&reported);
        let key = evaluating_derivations_on(&case, W1, e1).await;
        case.eval_result(&key, vec![reported]).await.unwrap();

        let others_remain = if withdrawn {
            case.graph
                .demote(gradient_graph::Demotion::CacheClaim {
                    cache: shared,
                    hash: hash.clone(),
                })
                .await
                .unwrap()
                .others_remain
        } else {
            true
        };

        let mut fetchable = Vec::new();
        for evaluation in [e2, e1, e3] {
            request_drvs(&case, evaluation, &[&base]).await;
            fetchable.push(is_fetchable_by_project_of(&case, e2, &hash).await);
        }
        assert!(is_fetchable_by_project_of(&case, e1, &hash).await);
        assert!(is_fetchable_by_project_of(&case, e3, &hash).await);

        let key = evaluating_derivations_on(&case, W2, e2).await;
        let split_evaluation = case.eval_result(&key, vec![file.derivation.clone()]).await;
        assert_eq!(
            (fetchable, split_evaluation.is_ok()),
            (vec![!withdrawn; 3], !withdrawn),
            "{split_evaluation:?}"
        );
        assert!(others_remain);
        case.finish().await;
    }
}

async fn is_fetchable_by_project_of(
    case: &SchedulerCase,
    evaluation: EvaluationId,
    hash: &str,
) -> bool {
    use gradient_db::store_path_content_variant_reader_choice::{
        StorePathContentVariantReader,
        get_trusted_content_variant_for_each_store_path_hash_for_project_shared_build_or_binary_cache as trusted_variants,
    };
    let reader = StorePathContentVariantReader::Project(case.db.project_of(evaluation).await);
    trusted_variants(&case.db.connection(), reader, &[hash.to_owned()])
        .await
        .unwrap()
        .contains_key(hash)
}

#[tokio::test]
async fn a_failed_build_never_deletes_a_drv_text_its_project_cannot_read() {
    for damaged in [false, true] {
        let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let case = SchedulerCase::start_with(
            shape()
                .evalq(e1)
                .worker_registration(W1)
                .evalq(e2)
                .worker_registration(W2)
                .projects_isolated(true),
            |config| config.trust.isolate_projects = true,
        )
        .await;
        let (foreign, own) = (drv_file(A, A_OUT), drv_file(B, B_OUT));
        let foreign = with_inline_bytes(&foreign, &foreign.text);
        let own = with_inline_bytes(&own, &own.text);
        let ((foreign_base, foreign_hash), (own_base, _)) =
            (base_and_hash(&foreign), base_and_hash(&own));
        let key = evaluating_derivations_on(&case, W1, e1).await;
        case.eval_result(&key, vec![foreign]).await.unwrap();
        if damaged {
            replace_stored_drv_text(&case, &foreign_hash, cut_off).await;
        }
        let project = case.db.project_of(e2).await;
        case.connect_for_projects(W2, w_all(), &[project]).await;
        let key = evaluating_derivations_on(&case, W2, e2).await;
        case.eval_result(&key, vec![own]).await.unwrap();
        case.upstream_probed(&[&own_base]).await;

        let missing = if damaged {
            foreign_base
        } else {
            format!("{foreign_hash}-other.drv")
        };
        fail_build_with_missing_drv(&case, W2, &own_base, &missing).await;

        assert!(
            case.stored_drv_text(&foreign_hash).await.is_some(),
            "damaged: {damaged}"
        );
        case.finish().await;
    }
}

#[tokio::test]
async fn a_failed_build_with_a_wrong_drv_name_keeps_the_valid_text_of_its_own_project() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let file = drv_file(A, A_OUT);
    let reported = with_inline_bytes(&file, &file.text);
    let (base, hash) = base_and_hash(&reported);
    case.eval_result(&key, vec![reported]).await.unwrap();
    case.upstream_probed(&[&base]).await;

    fail_build_with_missing_drv(&case, W1, &base, &format!("{hash}-other.drv")).await;

    assert!(case.stored_drv_text(&hash).await.is_some());
    case.finish().await;
}

#[tokio::test]
async fn drv_texts_of_a_worker_without_credentials_are_refused() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    case.db
        .execute("UPDATE worker_registration SET active = false")
        .await;
    let file = drv_file(A, A_OUT);
    let reported = with_inline_bytes(&file, &file.text);
    let (_, hash) = base_and_hash(&reported);

    assert!(case.eval_result(&key, vec![reported]).await.is_err());

    assert!(case.stored_drv_text(&hash).await.is_none());
    case.finish().await;
}

#[tokio::test]
async fn drv_texts_of_a_deleted_worker_stay_readable_through_their_caches() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start_with(
        shape()
            .evalq(e1)
            .worker_registration(W1)
            .worker_registration(W2)
            .projects_isolated(true),
        |config| config.trust.isolate_projects = true,
    )
    .await;
    let (a, b) = (drv_file(A, A_OUT), drv_file(B, B_OUT));
    let (a, b) = (
        with_inline_bytes(&a, &a.text),
        with_inline_bytes(&b, &b.text),
    );
    let ((a_base, a_hash), (b_base, b_hash)) = (base_and_hash(&a), base_and_hash(&b));
    let key = evaluating_derivations_on(&case, W1, e1).await;
    case.eval_result(&key, vec![a, b]).await.unwrap();
    case.db
        .execute(&format!(
            "UPDATE derivation_text_producer SET worker_registration = \
               (SELECT id FROM worker_registration WHERE worker_id = '{W2}') \
             WHERE derivation = (SELECT id FROM derivation WHERE hash = '{b_hash}'); \
             DELETE FROM worker_registration WHERE worker_id = '{W1}'"
        ))
        .await;

    request_drvs(&case, e1, &[&a_base, &b_base]).await;

    for hash in [&a_hash, &b_hash] {
        assert!(is_fetchable_by_project_of(&case, e1, hash).await, "{hash}");
    }
    case.finish().await;
}

#[tokio::test]
async fn a_repeated_report_adds_a_new_cache_and_keeps_the_earlier_one() {
    let e1 = EvaluationId::now_v7();
    let (first, second) = (CacheId::now_v7(), CacheId::now_v7());
    let case = SchedulerCase::start(
        shape()
            .evalq(e1)
            .worker_registration(W1)
            .into_cache(first)
            .into_cache(second),
    )
    .await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let file = drv_file(A, A_OUT);
    let reported = with_inline_bytes(&file, &file.text);
    for writable in [first, second] {
        case.db
            .execute(&format!(
                "UPDATE project_cache SET sign_outputs = false, \
                 mode = CASE WHEN cache = '{writable}' THEN 0 ELSE 1 END"
            ))
            .await;
        case.eval_result(&key, vec![reported.clone()])
            .await
            .unwrap();
    }

    assert_eq!(
        case.count(&format!(
            "SELECT count(*) FROM derivation_text_producer \
             WHERE writable_cache_uuids @> ARRAY['{first}', '{second}']::uuid[] \
               AND cardinality(writable_cache_uuids) = 2"
        ))
        .await,
        1
    );
    case.finish().await;
}

#[tokio::test]
async fn a_valid_old_object_is_used_when_the_drv_text_is_damaged() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let file = drv_file(A, A_OUT);
    let (_, hash) = base_and_hash(&file.derivation);
    case.upload_drv(&key, &file.derivation).await;
    case.eval_result(&key, vec![with_inline_bytes(&file, &file.text)])
        .await
        .unwrap();
    replace_stored_drv_text(&case, &hash, cut_off).await;

    let project = case.db.project_of(e1).await;
    let mapper = case.ctx.project_mapper(project).await.unwrap();
    let (db, paths) = (case.db.connection(), [file.derivation.drv_path.clone()]);
    let files = TrustedDerivationFiles::lookup_trusted_copies(
        &db,
        &case.ctx.storage.nar_storage,
        &mapper,
        project,
        &paths,
    )
    .await
    .unwrap();
    let record = files.read_verified_derivation(&paths[0]).await.unwrap();
    let bytes = files
        .read_verified_derivation_bytes(&paths[0], &VerifiedDerivationCache::default())
        .await
        .unwrap();

    assert_eq!(record.unwrap().verified_derivation_file_bytes(), file.text);
    assert_eq!(bytes.unwrap().as_ref(), file.text);
    case.finish().await;
}

#[tokio::test]
async fn a_drv_reported_by_a_second_project_keeps_its_text_and_adds_the_reporter() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(
        shape()
            .evalq(e1)
            .worker_registration(W1)
            .evalq(e2)
            .worker_registration(W2),
    )
    .await;
    let file = drv_file(A, A_OUT);
    let reported = with_inline_bytes(&file, &file.text);
    let (_, hash) = base_and_hash(&reported);
    let key = evaluating_derivations_on(&case, W1, e1).await;
    case.eval_result(&key, vec![reported.clone()])
        .await
        .unwrap();
    let first = case.stored_drv_text(&hash).await;
    assert!(first.is_some());

    let key = evaluating_derivations_on(&case, W2, e2).await;
    case.eval_result(&key, vec![reported]).await.unwrap();

    assert_eq!(case.stored_drv_text(&hash).await, first);
    assert_eq!(
        case.count("SELECT count(DISTINCT worker_registration) FROM derivation_text_producer")
            .await,
        2
    );

    case.finish().await;
}

#[tokio::test]
async fn an_acknowledged_drv_text_is_committed_synchronously() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    case.db
        .execute(
            "CREATE TABLE commit_setting (value text); \
             CREATE FUNCTION note_commit_setting() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN INSERT INTO commit_setting VALUES (current_setting('synchronous_commit')); RETURN NULL; END $$; \
             CREATE CONSTRAINT TRIGGER note_commit_setting AFTER INSERT ON derivation_text \
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION note_commit_setting();",
        )
        .await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let file = drv_file(A, A_OUT);
    case.eval_result(&key, vec![with_inline_bytes(&file, &file.text)])
        .await
        .unwrap();

    assert_eq!(
        case.count("SELECT count(*) FROM commit_setting WHERE value = 'on'")
            .await,
        1
    );

    case.finish().await;
}

#[tokio::test]
async fn inline_drv_bytes_that_do_not_hash_to_the_path_fail_the_batch() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let tampered = with_inline_bytes(&drv_file(A, A_OUT), &drv_file(B, B_OUT).text);
    let (_, hash) = base_and_hash(&tampered);

    let error = case.eval_result(&key, vec![tampered]).await.unwrap_err();
    assert!(
        error.to_string().contains("does not match its path"),
        "{error:#}"
    );
    assert!(case.stored_drv_text(&hash).await.is_none());

    case.finish().await;
}

#[tokio::test]
async fn inline_drv_batch_recorded_when_nar_storage_refuses_writes() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let file = drv_file(A, A_OUT);
    let reported = with_inline_bytes(&file, &file.text);
    let (base, hash) = base_and_hash(&reported);
    let storage = case.ctx.storage.nar_storage.local_base().unwrap();
    let blocked = storage.join("nars");
    std::fs::write(&blocked, b"").unwrap();

    case.eval_result(&key, vec![reported]).await.unwrap();
    assert!(case.stored_drv_text(&hash).await.is_some());

    let project = case.db.project_of(e1).await;
    let mapper = case.ctx.project_mapper(project).await.unwrap();
    let requested = [format!("/nix/store/{base}")];
    gradient_graph::write_drv_on_request(&case.graph, &case.ctx, &mapper, project, &requested)
        .await
        .unwrap_err();
    assert!(case.cached_path(&hash).await.is_none());

    std::fs::remove_file(&blocked).unwrap();
    request_drvs(&case, e1, &[&base]).await;
    assert!(case.cached_path(&hash).await.is_some());

    case.finish().await;
}

#[tokio::test]
async fn a_batch_with_one_mismatching_inline_drv_stores_no_drv_file() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).worker_registration(W1)).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let (valid, mismatching) = (drv_file(A, A_OUT), drv_file(B, B_OUT));
    let batch = vec![
        with_inline_bytes(&valid, &valid.text),
        with_inline_bytes(&mismatching, &valid.text),
    ];
    let (_, valid_hash) = base_and_hash(&batch[0]);

    case.eval_result(&key, batch).await.unwrap_err();
    assert!(case.stored_drv_text(&valid_hash).await.is_none());
    let stored_nars = case
        .ctx
        .storage
        .nar_storage
        .local_base()
        .expect("tests store NARs on the local disk")
        .join("nars");
    assert!(!stored_nars.exists(), "{stored_nars:?}");

    case.finish().await;
}

#[tokio::test]
async fn isolated_project_may_not_name_an_unreported_input_derivation_of_another_project() {
    for (isolate_projects, reports_input) in [(false, false), (true, false), (true, true)] {
        let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let case = SchedulerCase::start_with(
            shape()
                .evalq(e1)
                .worker_registration(W1)
                .evalq(e2)
                .worker_registration(W2)
                .projects_isolated(isolate_projects),
            move |config| config.trust.isolate_projects = isolate_projects,
        )
        .await;
        let leaf = drv_file(B, B_OUT);
        let (leaf_base, _) = base_and_hash(&leaf.derivation);
        let parent = DerivationFileFromReportedFacts::from_reported_derivation_facts(&with_attr(
            with_output(drv(A, &[&leaf_base]), A_OUT),
            &attr_of(A),
        ));
        let key = evaluating_derivations_on(&case, W1, e1).await;
        case.eval_result(&key, vec![with_inline_bytes(&leaf, &leaf.text)])
            .await
            .unwrap();

        let key = evaluating_derivations_on(&case, W2, e2).await;
        if reports_input {
            case.eval_result(&key, vec![with_inline_bytes(&leaf, &leaf.text)])
                .await
                .unwrap();
            let (_, leaf_hash) = base_and_hash(&leaf.derivation);
            let readable = gradient_db::derivation_texts::readable_derivations(
                &case.db.connection(),
                case.db.project_of(e2).await,
                std::slice::from_ref(&leaf_hash),
            )
            .await
            .unwrap();
            assert!(readable.contains_key(&leaf_hash));
        }
        let reported = case
            .eval_result(&key, vec![with_inline_bytes(&parent, &parent.text)])
            .await;
        if isolate_projects && !reports_input {
            let error = reported.unwrap_err().to_string();
            assert!(error.contains("did not store"), "{error}");
        } else {
            reported.unwrap();
        }
        case.finish().await;
    }
}

#[tokio::test]
async fn an_oversized_drv_without_drv_bytes_still_needs_the_uploaded_file() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(shape().evalq(e1).evalq(e2).worker_registration(W1)).await;
    let key = evaluating_derivations_on(&case, W1, e1).await;
    let oversized_without_bytes = drv_file(A, A_OUT).derivation;
    let (base, hash) = base_and_hash(&oversized_without_bytes);

    let error = case
        .eval_result(&key, vec![oversized_without_bytes.clone()])
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("was not uploaded or does not match its path"),
        "{error:#}"
    );

    let key = evaluating_derivations_on(&case, W2, e2).await;
    case.upload_drv(&key, &oversized_without_bytes).await;
    case.eval_result(&key, vec![oversized_without_bytes])
        .await
        .unwrap();
    assert!(case.cached_path(&hash).await.is_some());
    assert_eq!(case.db.derivation(&base).await.hash, hash);

    case.finish().await;
}

#[tokio::test]
async fn an_inline_drv_batch_is_recorded_when_project_store_paths_are_mapped() {
    use gradient_entity::RotatedHashMapping;

    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start_with_store_path_mapping(
        shape().evalq(e1).worker_registration(W1),
        Arc::new(RotatedHashMapping),
    )
    .await;
    let project = case.db.project_of(e1).await;
    let mapper = case.ctx.project_mapper(project).await.unwrap();
    let key = evaluating_derivations_on(&case, W1, e1).await;

    let leaf = drv_file(B, B_OUT);
    let (leaf_client_base, _) = base_and_hash(&leaf.derivation);
    let parent = DerivationFileFromReportedFacts::from_reported_derivation_facts(&with_attr(
        with_output(drv(A, &[&leaf_client_base]), A_OUT),
        &attr_of(A),
    ));

    let map_reported = |file: &DerivationFileFromReportedFacts| {
        let mut reported = with_inline_bytes(file, &file.text);
        reported.drv_path = mapper
            .inbound_text_if_exact_store_path(&reported.drv_path)
            .unwrap();
        for output in &mut reported.outputs {
            output.path = mapper
                .inbound_text_if_exact_store_path(&output.path)
                .unwrap();
        }
        for dep in &mut reported.dependencies {
            *dep = mapper.inbound_text_if_exact_store_path(dep).unwrap();
        }
        for src in &mut reported.input_sources {
            *src = mapper.inbound_text_if_exact_store_path(src).unwrap();
        }
        reported
    };

    let mapped_leaf = map_reported(&leaf);
    let mapped_parent = map_reported(&parent);
    let (leaf_base, leaf_hash) = base_and_hash(&mapped_leaf);
    let (parent_base, parent_hash) = base_and_hash(&mapped_parent);
    assert_ne!(
        leaf.derivation.drv_path, mapped_leaf.drv_path,
        "rotated mapping changes the stored path hash"
    );

    case.eval_result(&key, vec![mapped_leaf, mapped_parent])
        .await
        .unwrap();

    request_drvs(&case, e1, &[&leaf_base, &parent_base]).await;
    let stored_leaf = case
        .cached_path(&leaf_hash)
        .await
        .expect("mapped leaf drv is stored");
    assert!(stored_leaf.server_computed_store_path);
    let stored_parent = case
        .cached_path(&parent_hash)
        .await
        .expect("mapped parent drv is stored");
    assert!(stored_parent.server_computed_store_path);
    assert_eq!(
        stored_parent.references.as_deref(),
        Some(leaf_base.as_str())
    );

    case.finish().await;
}

#[tokio::test]
async fn skipped_attributes_are_excluded_from_the_job_wildcards() {
    let e1 = EvaluationId::now_v7();
    let case = SchedulerCase::start(shape().evalq(e1).wildcard("checks.*.*").evaluation_option(
        |evaluation| {
            evaluation.skipped_attributes = vec!["checks.x86_64-linux.\"vm.api\"".into()];
        },
    ))
    .await;
    case.connect(W1, w_all()).await;

    case.assign_queued_evals().await;

    let job = flake_job(&case, &eval_key(e1)).await;
    assert_eq!(
        job.wildcards,
        ["checks.*.*", "!checks.x86_64-linux.\"vm.api\""]
    );
    case.finish().await;
}
