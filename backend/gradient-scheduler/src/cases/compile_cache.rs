/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::ids::EvaluationId;
use gradient_fixtures::shape::{Shape, shape};
use gradient_types::branch_key;
use gradient_wire::types::{CompileCache, JobKind};

use super::{A, A_OUT, CaseShapes, SchedulerCase, w_all};

const W1: &str = "w1";
const W2: &str = "w2";

fn wanted_check(shape: Shape, evaluation: EvaluationId, enable_compile_cache: bool) -> Shape {
    shape
        .one(evaluation, A, A_OUT)
        .entry_point("checks.x86_64-linux.clippy")
        .evaluation_option(|e| e.branch = branch_key::branch("main"))
        .task_option(|task| task.enable_compile_cache = enable_compile_cache)
}

async fn queued_compile_cache(case: &SchedulerCase) -> Option<CompileCache> {
    let jobs = crate::loops::pending_build_jobs(&case.scheduler, vec![case.sb(A).await])
        .await
        .expect("the ready build loads");
    jobs[0].1.job.build.compile_cache.clone()
}

async fn sent_compile_cache(
    case: &SchedulerCase,
    before_the_claim: impl AsyncFnOnce(),
) -> Option<CompileCache> {
    case.connect(W1, w_all()).await;
    case.admit_startable_moves().await;
    case.scheduler.update_job_limit(W1, JobKind::Build, 1).await;
    case.scheduler.counts().await.expect("the scheduler counts");
    let picked = case.drain_picked_assignments(W1);
    assert!(
        picked[0]
            .job
            .build_spec()
            .expect("a build is picked")
            .compile_cache
            .is_some()
    );
    before_the_claim().await;
    let claimed = case
        .scheduler
        .claim_assignments_for_worker(W1, picked)
        .await;
    let sent = &claimed[0]
        .job
        .build_spec()
        .expect("a build is claimed")
        .compile_cache;
    let (_, kept) = claimed[0]
        .pending
        .derivation_build_job()
        .expect("a build is claimed");
    assert_eq!(&kept.job.build.compile_cache, sent);
    sent.clone()
}

#[tokio::test]
async fn only_a_task_with_the_switch_gets_a_build_order_with_a_compile_cache() {
    for enabled in [true, false] {
        let evaluation = EvaluationId::now_v7();
        let case = SchedulerCase::start(wanted_check(shape(), evaluation, enabled)).await;
        let settings = queued_compile_cache(&case).await;
        assert_eq!(settings.is_some(), enabled);
        if let Some(settings) = settings {
            assert_eq!(settings.read_folder_names.len(), 1);
            assert_eq!(
                settings.save_folder.as_ref(),
                settings.read_folder_names.first()
            );
        }
        case.finish().await;
    }
}

#[tokio::test]
async fn a_build_is_incremental_when_only_checks_want_it() {
    let case = SchedulerCase::start(wanted_check(shape(), EvaluationId::now_v7(), true)).await;
    let incremental = async || {
        queued_compile_cache(&case)
            .await
            .expect("the cache is on")
            .incremental
    };
    assert!(!incremental().await, "a package wants the build too");
    case.db
        .execute("DELETE FROM entry_point WHERE eval LIKE 'pkg.%'")
        .await;
    assert!(incremental().await);
    case.finish().await;
}

#[tokio::test]
async fn fixed_outputs_and_other_systems_use_no_compile_cache() {
    for shape in [
        wanted_check(shape(), EvaluationId::now_v7(), true)
            .derivation_option(|derivation| derivation.is_fixed_output = true),
        wanted_check(shape(), EvaluationId::now_v7(), true)
            .derivation_option(|derivation| derivation.architecture = "aarch64-darwin".into()),
    ] {
        let case = SchedulerCase::start(shape).await;
        assert_eq!(queued_compile_cache(&case).await, None);
        case.finish().await;
    }
}

#[tokio::test]
async fn a_task_without_the_switch_that_joins_a_queued_build_turns_the_compile_cache_off() {
    let (first, joining) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(wanted_check(
        wanted_check(shape(), first, true),
        joining,
        true,
    ))
    .await;
    let task = case.db.task_of(joining).await;
    let sent = sent_compile_cache(&case, async || {
        case.db
            .execute(&format!(
                "UPDATE task SET enable_compile_cache = false WHERE id = '{task}'"
            ))
            .await;
    })
    .await;
    assert_eq!(sent, None);
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

#[tokio::test]
async fn a_queued_build_keeps_its_compile_cache_when_every_task_has_the_switch() {
    let (first, joining) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = SchedulerCase::start(wanted_check(
        wanted_check(shape(), first, true),
        joining,
        true,
    ))
    .await;
    assert!(sent_compile_cache(&case, async || {}).await.is_some());
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}

#[tokio::test]
async fn a_build_that_lost_its_worker_starts_again_without_the_compile_cache() {
    let case = SchedulerCase::start(wanted_check(shape(), EvaluationId::now_v7(), true)).await;
    let a = case.key(A).await;
    let compile_cache_sent_to = async |worker| {
        case.build_kick_pass().await;
        let assignment = case
            .request_job(worker, JobKind::Build)
            .await
            .expect("the scheduler offers the build");
        let spec = assignment.job.build_spec().expect("a build is offered");
        spec.compile_cache.clone()
    };

    case.connect(W1, w_all()).await;
    case.admit_startable_moves().await;
    assert!(compile_cache_sent_to(W1).await.is_some());
    case.report_building(W1, &a).await;
    case.disconnect(W1).await;
    case.settled().await;

    case.connect(W2, w_all()).await;
    assert_eq!(compile_cache_sent_to(W2).await, None);
    case.stop_actors_and_delete_test_database_without_final_checks()
        .await;
}
