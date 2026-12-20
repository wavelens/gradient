/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::graph::repair::RepairScope;
use gradient_db::scheduling::dependency_graph::EvaluationDerivation;
use gradient_entity::build::BuildStatus;
use gradient_entity::cache_upstream::CacheUpstreamKind;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{CacheId, CacheUpstreamId, EvaluationId};
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_fixtures::database::TestDependencyLink;
use gradient_fixtures::shape::shape;
use gradient_wire::types::BuildFailureKind;

use super::{
    A, A_OUT, B, B_OUT, B_OUT2, BD, BD_OUT, Case, P, P_OUT, R, R_OUT, S, S_OUT, T, X, X_OUT,
    drv_nar, nar, pass, with_references,
};
use crate::messages::Transition;

async fn substitute_miss(case: &Case, evaluation: EvaluationId) {
    case.assigned(evaluation, A, true)
        .await
        .expect("a worker claims the passthrough A");

    case.build_started(A).await;
    case.build_failed(A, BuildFailureKind::SubstituteUnavailable, &[])
        .await;

    case.close_assignment(A).await;
}

#[tokio::test]
async fn u01_a_passthrough_completes_as_substituted_and_is_fetchable_after_its_runtime_dependency()
{
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(X)
            .inputs_recorded()
            .entry_point("pkg.x")
            .job()
            .probed()
            .drv_cached()
            .output(X_OUT)
            .depends_on(A)
            .derivation(A)
            .inputs_recorded()
            .job()
            .probed()
            .output(A_OUT)
            .cache_available()
            .runtime_depends_on(R)
            .depends_on(BD)
            .build_status(BuildStatus::Queued)
            .derivation(R)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(R_OUT)
            .build_status(BuildStatus::Queued)
            .derivation(BD)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(BD_OUT)
            .build_status(BuildStatus::Skipped),
    )
    .await;

    case.assigned(e1, A, true)
        .await
        .expect("step 1: a worker claims the passthrough A");

    case.build_started(A).await;

    case.zero_drift("step 1").await;

    case.commit_nar(with_references(
        nar(A_OUT, "a"),
        &[(A_OUT, "a"), (R_OUT, "r")],
    ))
    .await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.missing_runtime_deps),
        (BuildStatus::Building, 1),
        "after 2: sb(A) status, missing_runtime_deps"
    );

    case.zero_drift("step 2").await;

    case.build_output(A, true).await;
    case.build_completed(A).await;

    let (a, x) = (case.sb(A).await, case.sb(X).await);
    assert_eq!(
        (a.status, a.fetchable, a.wanted),
        (BuildStatus::Substituted, false, true),
        "after 3: sb(A) status, fetchable, wanted"
    );

    assert_eq!(
        (x.status, x.blocking_deps),
        (BuildStatus::Created, 1),
        "after 3: sb(X) status, blocking_deps"
    );

    let bd = case.sb(BD).await.status;
    assert_eq!(bd, BuildStatus::Skipped, "after 3: sb(Bd).status");
    case.zero_drift("step 3").await;

    case.assigned(e1, R, false)
        .await
        .expect("a worker claims R");
    case.build_started(R).await;
    case.commit_nar(with_references(nar(R_OUT, "r"), &[(R_OUT, "r")]))
        .await;

    case.build_completed(R).await;

    let (a, x) = (case.sb(A).await, case.sb(X).await);
    assert!(case.sb(R).await.fetchable, "after 4: sb(R) fetchable");
    assert!(a.fetchable, "after 4: sb(A) fetchable: {a:?}");
    assert_eq!(
        (x.status, x.blocking_deps),
        (BuildStatus::Queued, 0),
        "after 4: sb(X) status, blocking_deps"
    );

    let counters = case.counters(e1).await;
    assert_eq!(counters, [4, 1, 0, 1, 0], "after 4: counters(E1)");
    case.zero_drift("step 4").await;
    case.finish().await;
}

#[tokio::test]
async fn u02_two_substitute_misses_in_the_same_evaluation_give_the_passthrough_up() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(pass(e1).evaluation_status(EvaluationStatus::Building)).await;

    substitute_miss(&case, e1).await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.cache_available),
        (BuildStatus::Queued, true),
        "after 1: sb(A) status, cache_available"
    );

    let attempts = case.attempts(A).await;
    assert_eq!(attempts.len(), 1, "after 1: attempts of A: {attempts:?}");
    let b = case.sb(B).await.status;
    assert_eq!(b, BuildStatus::Skipped, "after 1: sb(B).status");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [2, 1, 0, 1, 0], "after 1: counters(E1)");
    case.zero_drift("step 1").await;

    substitute_miss(&case, e1).await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.cache_available, a.attempt),
        (BuildStatus::Created, false, 0),
        "after 2: sb(A) status, cache_available, attempt"
    );

    assert_eq!(
        (a.probed, a.wanted, a.blocking_deps),
        (true, true, 1),
        "after 2: sb(A) probed, wanted, blocking_deps"
    );

    let out = case.output_of(A, "out").await;
    assert_eq!(
        (
            out.external_url,
            out.nar_hash,
            out.file_hash,
            out.file_size,
            out.references
        ),
        (None, None, None, None, None),
        "after 2: output(A,out) url, nar_hash, file_hash, file_size, references_list"
    );

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.attempt, b.wanted),
        (BuildStatus::Queued, 0, true),
        "after 2: sb(B) status, attempt, wanted"
    );

    let counters = case.counters(e1).await;
    assert_eq!(counters, [2, 2, 0, 1, 0], "after 2: counters(E1)");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn exhausted_substitute_misses_drop_the_cached_output_size() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(pass(e1).evaluation_status(EvaluationStatus::Building)).await;
    let a = case.db.id_of(A).await;
    let graph = &case.ctx.memory.derivation_dependencies;
    graph.add_derivations(
        None,
        &[EvaluationDerivation {
            id: a,
            hash: a.to_string(),
            name: "a".into(),
            drv_file_reported: true,
            build_dependency_ids: Vec::new(),
        }],
    );
    graph.store_output_sizes(&[(a, 5)]);

    substitute_miss(&case, e1).await;
    assert_eq!(graph.cached_output_bytes(a), Some(5), "after 1");
    substitute_miss(&case, e1).await;

    assert_eq!(case.output_of(A, "out").await.nar_size, None, "after 2");
    assert_eq!(graph.cached_output_bytes(a), None, "after 2");
    case.finish().await;
}

#[tokio::test]
async fn u07_giving_up_a_passthrough_held_by_a_never_copy_upstream_makes_its_path_missing_for_a_referrer()
 {
    let (e1, never_copy) = (EvaluationId::now_v7(), CacheUpstreamId::now_v7());
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .into_cache(CacheId::now_v7())
            .upstream(
                never_copy,
                "https://never-copy.example",
                "never-copy-1:key",
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadOnly,
                true,
            )
            .never_copy_to_cache()
            .derivation(P)
            .inputs_recorded()
            .entry_point("pkg.p")
            .job()
            .probed()
            .drv_cached()
            .output(P_OUT)
            .build_status(BuildStatus::Completed)
            .cached_output(P)
            .runtime_depends_on(A)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .probed()
            .output(A_OUT)
            .cache_available()
            .verified_by(never_copy)
            .depends_on(B)
            .build_status(BuildStatus::Queued)
            .derivation(B)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .build_status(BuildStatus::Skipped),
    )
    .await;
    let missing_a_out = format!(
        "SELECT count(*) FROM path_closure_completeness WHERE hash = '{A_OUT}' AND is_missing"
    );
    assert_eq!(case.closure_state(P).await, (true, 0), "before: sb(P)");
    assert_eq!(case.count(&missing_a_out).await, 0, "before: A_OUT is held");

    substitute_miss(&case, e1).await;
    substitute_miss(&case, e1).await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.cache_available),
        (BuildStatus::Created, false),
        "after 2: sb(A) status, cache_available"
    );
    let out = case.output_of(A, "out").await;
    assert_eq!(
        (out.external_url, out.verified_by_upstream),
        (None, None),
        "after 2: output(A,out) url, verified_by_upstream"
    );
    assert_eq!(
        case.count(&missing_a_out).await,
        1,
        "after 2: A_OUT is missing"
    );
    assert_eq!(case.closure_state(P).await, (false, 1), "after 2: sb(P)");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn u03_substitute_misses_in_two_evaluations_do_not_add_up() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        pass(e1)
            .evaluation_status(EvaluationStatus::Building)
            .evaluation(e2)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .entry_point("pkg.a")
            .job(),
    )
    .await;

    substitute_miss(&case, e1).await;

    case.zero_drift("step 1").await;

    substitute_miss(&case, e2).await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.cache_available),
        (BuildStatus::Queued, true),
        "after 2: sb(A) status, cache_available"
    );

    let b = case.sb(B).await.status;
    assert_eq!(b, BuildStatus::Skipped, "after 2: sb(B).status");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn u04_a_given_up_passthrough_stays_a_builder_and_queues_after_its_drv_commit() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(pass(e1).evaluation_status(EvaluationStatus::Building)).await;
    substitute_miss(&case, e1).await;
    substitute_miss(&case, e1).await;
    let (a, b) = (case.sb(A).await, case.sb(B).await);
    assert_eq!(
        (a.status, a.cache_available, a.probed, b.status),
        (BuildStatus::Created, false, true, BuildStatus::Queued),
        "given: sb(A) status, cache_available, probed and sb(B).status after U02 step 2"
    );

    case.zero_drift("the given state").await;

    let gained = case.upstream_probed(&[A]).await;

    assert!(gained.is_empty(), "after 1: result == []: {gained:?}");
    let a = case.sb(A).await.status;
    assert_eq!(a, BuildStatus::Created, "after 1: sb(A).status");
    case.zero_drift("step 1").await;

    case.assigned(e1, B, false)
        .await
        .expect("a worker claims B");
    case.build_started(B).await;
    case.commit_nar(with_references(nar(B_OUT, "b"), &[(B_OUT, "b")]))
        .await;

    case.build_completed(B).await;

    assert!(case.sb(B).await.fetchable, "after 2: sb(B) fetchable");
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.blocking_deps),
        (BuildStatus::Created, 0),
        "after 2: sb(A) status, blocking_deps"
    );

    case.zero_drift("step 2").await;

    case.commit_nar(drv_nar(A)).await;

    let a = case.sb(A).await.status;
    assert_eq!(a, BuildStatus::Queued, "after 3: sb(A).status");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [2, 1, 0, 1, 0], "after 3: counters(E1)");
    case.zero_drift("step 3").await;
    case.finish().await;
}

fn substituted_parent_with_runtime_dependency_on_unrecorded_twin(
    e1: EvaluationId,
    recorded_twin: bool,
    twin_cache_available: bool,
) -> gradient_fixtures::shape::Shape {
    let shape = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(X)
        .inputs_recorded()
        .entry_point("pkg.x")
        .job()
        .probed()
        .drv_cached()
        .output(X_OUT)
        .depends_on(A)
        .derivation(A)
        .inputs_recorded()
        .job()
        .probed()
        .output(A_OUT)
        .cached_output(A)
        .runtime_depends_on_output(S, "out")
        .build_status(BuildStatus::Substituted)
        .derivation(S)
        .job()
        .probed()
        .output(S_OUT)
        .named_output(B_OUT2, "man");
    let shape = if twin_cache_available {
        shape.cache_available().build_status(BuildStatus::Queued)
    } else if recorded_twin {
        shape.build_status(BuildStatus::Skipped)
    } else {
        shape
    };
    if !recorded_twin {
        return shape;
    }
    shape
        .derivation(T)
        .inputs_recorded()
        .probed()
        .drv_cached()
        .output(S_OUT)
        .unneeded_output(B_OUT2, "man")
        .cached_output(T)
        .build_status(BuildStatus::Substituted)
        .derivation(X)
        .build_status(BuildStatus::Queued)
}

#[tokio::test]
async fn u04_parent_closure_complete_from_start() {
    let e1 = EvaluationId::now_v7();
    let case =
        Case::start(substituted_parent_with_runtime_dependency_on_unrecorded_twin(e1, true, false))
            .await;

    assert_eq!(case.closure_state(A).await, (true, 0), "seed: A complete");
    assert!(!case.sb(S).await.wanted, "seed: sb(S).wanted");
    assert_eq!(
        case.dependency_link(A, T).await,
        Some(TestDependencyLink::Runtime),
        "seed: edge(A, T)"
    );
    assert_eq!(case.status(X).await, BuildStatus::Queued, "seed: X queues");

    case.transition(Transition::Repair {
        scope: RepairScope::Unstick(e1),
    })
    .await;

    assert_eq!(
        case.closure_state(A).await,
        (true, 0),
        "after 1: A complete"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn u05_a_cache_available_build_without_recorded_inputs_queues_as_a_passthrough() {
    let e1 = EvaluationId::now_v7();
    let case =
        Case::start(substituted_parent_with_runtime_dependency_on_unrecorded_twin(e1, false, true))
            .await;

    assert!(
        !case.derivation(S).await.inputs_recorded,
        "seed: S unrecorded"
    );
    assert_eq!(case.status(S).await, BuildStatus::Queued, "seed: S queues");

    case.transition(Transition::Repair {
        scope: RepairScope::Unstick(e1),
    })
    .await;

    assert_eq!(
        case.status(S).await,
        BuildStatus::Queued,
        "after 1: S stays queued"
    );
    assert_eq!(
        case.dependency_link(A, S).await,
        Some(TestDependencyLink::Runtime),
        "after 1: edge(A, S), no recorded twin to move it to"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn u06_a_stale_twin_reached_only_by_a_reference_is_substituted_and_the_top_queues() {
    let e1 = EvaluationId::now_v7();
    let case =
        Case::start(substituted_parent_with_runtime_dependency_on_unrecorded_twin(e1, false, true))
            .await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.fetchable, a.missing_runtime_deps),
        (false, 1),
        "seed: sb(A) fetchable, missing_runtime_deps"
    );
    let s = case.sb(S).await;
    assert_eq!(
        (s.status, s.wanted, s.cache_available),
        (BuildStatus::Queued, true, true),
        "seed: sb(S) status, wanted, cache_available"
    );
    case.zero_drift("seed").await;

    case.assigned(e1, S, true)
        .await
        .expect("step 1: a worker claims the passthrough S");
    case.build_started(S).await;
    case.commit_nar(with_references(nar(S_OUT, "s"), &[(S_OUT, "s")]))
        .await;
    case.commit_nar(with_references(nar(B_OUT2, "s-man"), &[(B_OUT2, "s-man")]))
        .await;
    case.build_output(S, true).await;
    case.build_completed(S).await;

    let s = case.sb(S).await;
    assert_eq!(
        (s.status, s.fetchable),
        (BuildStatus::Substituted, true),
        "after 1: sb(S) status, fetchable"
    );
    let a = case.sb(A).await;
    assert_eq!(
        (a.fetchable, a.missing_runtime_deps),
        (true, 0),
        "after 1: sb(A) fetchable, missing_runtime_deps"
    );
    assert_eq!(
        case.queue_state(X).await,
        (BuildStatus::Queued, 0),
        "after 1: sb(X) status, blocking_deps"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

fn substituted_with_runtime_dependency_on_unneeded_twin_output(
    e1: EvaluationId,
    new_derivation_exists: bool,
) -> gradient_fixtures::shape::Shape {
    let producer = if new_derivation_exists { S } else { T };
    let shape = shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(T)
        .inputs_recorded()
        .probed()
        .cache_available()
        .drv_cached()
        .output(S_OUT)
        .unneeded_output(B_OUT2, "man")
        .cached_output(T)
        .build_status(BuildStatus::Substituted)
        .derivation(X)
        .inputs_recorded()
        .entry_point("pkg.x")
        .job()
        .probed()
        .drv_cached()
        .output(X_OUT)
        .depends_on(A)
        .derivation(A)
        .inputs_recorded()
        .job()
        .probed()
        .output(A_OUT)
        .cached_output(A)
        .runtime_depends_on_output(producer, "man")
        .build_status(BuildStatus::Substituted);
    if !new_derivation_exists {
        return shape;
    }
    shape
        .derivation(S)
        .inputs_recorded()
        .job()
        .probed()
        .drv_cached()
        .output(S_OUT)
        .named_output(B_OUT2, "man")
        .build_status(BuildStatus::Queued)
}

#[tokio::test]
async fn u08_sole_producer_builds_requeued_output() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(substituted_with_runtime_dependency_on_unneeded_twin_output(
        e1, false,
    ))
    .await;

    let t = case.sb(T).await;
    assert_eq!(
        (t.fetchable, t.wanted),
        (true, false),
        "seed: sb(T) fetchable, wanted"
    );
    assert_eq!(
        case.sb(A).await.missing_runtime_deps,
        1,
        "seed: sb(A).missing_runtime_deps"
    );

    case.requeue_needed_outputs().await;

    let t = case.sb(T).await;
    assert_eq!(
        (t.status, t.wanted, t.unneeded_outputs),
        (BuildStatus::Queued, true, Vec::<String>::new()),
        "after 1: sb(T) status, wanted, unneeded_outputs"
    );
    case.zero_drift("step 1").await;

    case.assigned(e1, T, false)
        .await
        .expect("step 2: a worker claims T");
    case.build_started(T).await;
    case.commit_nar(with_references(nar(S_OUT, "t"), &[(S_OUT, "t")]))
        .await;
    case.commit_nar(with_references(nar(B_OUT2, "t-man"), &[(B_OUT2, "t-man")]))
        .await;
    case.build_output(T, false).await;
    case.build_completed(T).await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.fetchable, a.missing_runtime_deps),
        (true, 0),
        "after 2: sb(A) fetchable, missing_runtime_deps"
    );
    assert_eq!(
        case.queue_state(X).await,
        (BuildStatus::Queued, 0),
        "after 2: sb(X) status, blocking_deps"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn u09_requeue_leaves_older_twin_output_unneeded() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(substituted_with_runtime_dependency_on_unneeded_twin_output(
        e1, true,
    ))
    .await;

    assert!(case.sb(S).await.wanted, "seed: sb(S).wanted");

    case.requeue_needed_outputs().await;

    let t = case.sb(T).await;
    assert_eq!(
        (t.status, t.wanted, t.fetchable, t.unneeded_outputs),
        (
            BuildStatus::Substituted,
            false,
            true,
            vec!["man".to_owned()]
        ),
        "after 1: sb(T) status, wanted, fetchable, unneeded_outputs"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}
