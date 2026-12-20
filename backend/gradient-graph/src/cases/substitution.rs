/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::graph::repair::RepairScope;
use gradient_entity::build::BuildStatus;
use gradient_entity::cache_upstream::CacheUpstreamKind;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{CacheId, CacheUpstreamId, EvaluationId};
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_fixtures::shape::{Shape, shape};

use super::{
    A, A_OUT, B, B_OUT, B_OUT2, B_OUT3, C, C_OUT, C_OUT2, Case, D, D_OUT, commit_of, narinfo,
};
use crate::messages::{Transition, UpstreamHit};
use gradient_wire::types::BuildFailureKind;
use std::convert::identity;

fn a_builds_with(evaluation: EvaluationId, outputs_of_b: &[&str]) -> Shape {
    shape()
        .evaluation(evaluation)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(A)
        .inputs_recorded()
        .entry_point("pkg.a")
        .job()
        .probed()
        .drv_cached()
        .output(A_OUT)
        .depends_on_outputs(B, outputs_of_b)
        .derivation(B)
        .inputs_recorded()
        .job()
        .drv_cached()
        .output(B_OUT)
        .named_output(B_OUT2, "dev")
        .depends_on(C)
        .derivation(C)
        .inputs_recorded()
        .job()
        .drv_cached()
        .output(C_OUT)
        .build_status(BuildStatus::Skipped)
}

async fn upstream_holds(case: &Case, outputs: &[(&str, &str)]) {
    let hits: Vec<_> = outputs
        .iter()
        .map(|(hash, package)| (*hash, narinfo(&[(hash, package)])))
        .collect();
    case.upstream_hits(&hits).await;
    case.upstream_probed(&[B]).await;
}

async fn substitute_b(case: &Case, evaluation: EvaluationId, outputs: &[(&str, &str)]) {
    case.assigned(evaluation, B, true)
        .await
        .expect("a worker claims the passthrough B");
    case.build_started(B).await;
    for (hash, package) in outputs {
        case.commit_nar(commit_of(hash, package, &[(hash, package)]))
            .await;
    }
    case.build_output(B, true).await;
    case.build_completed(B).await;
}

#[tokio::test]
async fn s01_a_build_needing_only_out_fetches_it_and_leaves_the_inputs_of_its_producer_unbuilt() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(a_builds_with(e1, &["out"])).await;

    upstream_holds(&case, &[(B_OUT, "b")]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.cache_available, b.unneeded_outputs),
        (BuildStatus::Queued, true, vec!["dev".to_owned()]),
        "after 1: sb(B) status, cache_available, unneeded_outputs"
    );
    let c = case.sb(C).await;
    assert_eq!(
        (c.status, c.wanted),
        (BuildStatus::Skipped, false),
        "after 1: sb(C) status, wanted"
    );
    case.zero_drift("step 1").await;

    substitute_b(&case, e1, &[(B_OUT, "b")]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.fetchable),
        (BuildStatus::Substituted, true),
        "after 2: sb(B) status, fetchable without its dev output"
    );
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.blocking_deps),
        (BuildStatus::Queued, 0),
        "after 2: sb(A) status, blocking_deps"
    );
    let c = case.sb(C).await.status;
    assert_eq!(c, BuildStatus::Skipped, "after 2: sb(C).status");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn s02_a_second_build_needing_the_missing_output_asks_again_then_turns_its_producer_into_a_real_build()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        a_builds_with(e1, &["out"])
            .derivation(D)
            .inputs_recorded()
            .entry_point("pkg.d")
            .job()
            .drv_cached()
            .output(D_OUT)
            .depends_on_outputs(B, &["dev"]),
    )
    .await;
    upstream_holds(&case, &[(B_OUT, "b")]).await;
    substitute_b(&case, e1, &[(B_OUT, "b")]).await;

    case.upstream_probed(&[D]).await;

    let d = case.sb(D).await;
    assert_eq!(
        (d.status, d.wanted, d.blocking_deps),
        (BuildStatus::Created, true, 1),
        "after 1: sb(D) waits for the dev output no cache holds"
    );
    case.zero_drift("step 1").await;

    let turned = case.requeue_needed_outputs().await;

    assert_eq!(turned, 1, "after 2: shared builds asked about again");
    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.cache_available, b.unneeded_outputs, b.probed),
        (BuildStatus::Created, false, Vec::<String>::new(), false),
        "after 2: sb(B) status, cache_available, unneeded_outputs, probed"
    );
    let c = case.sb(C).await;
    assert_eq!(
        (c.status, c.wanted),
        (BuildStatus::Skipped, false),
        "after 2: sb(C) waits for the answer about B"
    );
    case.zero_drift("step 2").await;

    case.upstream_probed(&[B]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.cache_available, b.fetchable),
        (BuildStatus::Created, false, false),
        "after 3: sb(B) status, cache_available, fetchable"
    );
    let c = case.sb(C).await;
    assert_eq!(
        (c.status, c.wanted),
        (BuildStatus::Created, true),
        "after 3: sb(C) status, wanted"
    );
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.blocking_deps),
        (BuildStatus::Created, 1),
        "after 3: sb(A) status, blocking_deps"
    );
    let d = case.sb(D).await.blocking_deps;
    assert_eq!(d, 1, "after 3: sb(D).blocking_deps");
    case.zero_drift("step 3").await;
    case.finish().await;
}

#[tokio::test]
async fn s03_a_producer_with_every_output_upstream_is_fetched_whole() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(a_builds_with(e1, &["out"])).await;

    upstream_holds(&case, &[(B_OUT, "b"), (B_OUT2, "b-dev")]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.cache_available, b.unneeded_outputs),
        (BuildStatus::Queued, true, Vec::<String>::new()),
        "after 1: sb(B) status, cache_available, unneeded_outputs"
    );
    case.zero_drift("step 1").await;

    substitute_b(&case, e1, &[(B_OUT, "b"), (B_OUT2, "b-dev")]).await;

    let (a, b, c) = (case.sb(A).await, case.sb(B).await, case.sb(C).await);
    assert_eq!(
        (b.status, b.fetchable),
        (BuildStatus::Substituted, true),
        "after 2: sb(B) status, fetchable"
    );
    assert_eq!(a.status, BuildStatus::Queued, "after 2: sb(A).status");
    assert_eq!(c.status, BuildStatus::Skipped, "after 2: sb(C).status");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn s04_a_producer_no_cache_holds_is_built() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(a_builds_with(e1, &["out"])).await;

    case.upstream_probed(&[B]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.cache_available, b.unneeded_outputs),
        (BuildStatus::Created, false, Vec::<String>::new()),
        "after 1: sb(B) status, cache_available, unneeded_outputs"
    );
    let c = case.sb(C).await;
    assert_eq!(
        (c.status, c.wanted),
        (BuildStatus::Created, true),
        "after 1: sb(C) status, wanted"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn s05_a_build_needing_an_output_no_cache_holds_keeps_its_producer_a_real_build() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(a_builds_with(e1, &["out", "dev"])).await;

    upstream_holds(&case, &[(B_OUT, "b")]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.cache_available, b.unneeded_outputs),
        (BuildStatus::Created, false, Vec::<String>::new()),
        "after 1: sb(B) status, cache_available, unneeded_outputs"
    );
    let c = case.sb(C).await;
    assert_eq!(
        (c.status, c.wanted),
        (BuildStatus::Created, true),
        "after 1: sb(C) status, wanted"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn s11_an_output_referenced_by_a_needed_sibling_output_keeps_its_producer_a_real_build() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(a_builds_with(e1, &["dev"])).await;

    case.upstream_hits(&[(B_OUT2, narinfo(&[(B_OUT2, "b-dev"), (B_OUT, "b")]))])
        .await;
    case.upstream_probed(&[B]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.cache_available, b.unneeded_outputs),
        (BuildStatus::Created, false, Vec::<String>::new()),
        "after 1: sb(B) status, cache_available, unneeded_outputs"
    );
    let c = case.sb(C).await;
    assert_eq!(
        (c.status, c.wanted),
        (BuildStatus::Created, true),
        "after 1: sb(C) status, wanted"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn s06_an_output_no_cache_holds_does_not_need_the_other_outputs_of_a_referenced_producer() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .probed()
            .drv_cached()
            .output(A_OUT)
            .depends_on_outputs(B, &["out"])
            .derivation(B)
            .inputs_recorded()
            .job()
            .drv_cached()
            .output(B_OUT)
            .named_output(B_OUT2, "dev")
            .depends_on_outputs(C, &["out"])
            .derivation(C)
            .inputs_recorded()
            .job()
            .drv_cached()
            .output(C_OUT)
            .named_output(C_OUT2, "man")
            .build_status(BuildStatus::Skipped),
    )
    .await;

    case.upstream_hits(&[
        (B_OUT, narinfo(&[(B_OUT, "b"), (C_OUT, "c")])),
        (C_OUT, narinfo(&[(C_OUT, "c")])),
    ])
    .await;
    case.upstream_probed(&[B, C]).await;

    let (b, c) = (case.sb(B).await, case.sb(C).await);
    assert_eq!(
        (b.cache_available, b.unneeded_outputs),
        (true, vec!["dev".to_owned()]),
        "after 1: sb(B) cache_available, unneeded_outputs"
    );
    assert_eq!(
        (c.cache_available, c.unneeded_outputs),
        (true, vec!["man".to_owned()]),
        "after 1: sb(C) cache_available, unneeded_outputs"
    );
    case.zero_drift("step 1").await;

    let turned = case.requeue_needed_outputs().await;

    assert_eq!(turned, 0, "after 2: shared builds turned into real builds");
    let c = case.sb(C).await;
    assert_eq!(
        (c.cache_available, c.unneeded_outputs),
        (true, vec!["man".to_owned()]),
        "after 2: sb(C) cache_available, unneeded_outputs"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn s07_a_producer_whose_needed_output_our_cache_already_holds_is_not_built() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(a_builds_with(e1, &["out"]).cached_output(B)).await;

    case.upstream_probed(&[B]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.cache_available, b.unneeded_outputs),
        (true, vec!["dev".to_owned()]),
        "after 1: sb(B) cache_available, unneeded_outputs"
    );
    let c = case.sb(C).await;
    assert_eq!(
        (c.status, c.wanted),
        (BuildStatus::Skipped, false),
        "after 1: sb(C) status, wanted"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn s08_a_producer_probed_before_our_cache_held_its_needed_output_is_not_built() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        a_builds_with(e1, &["out"])
            .cached_output(B)
            .derivation(B)
            .probed()
            .derivation(C)
            .build_status(BuildStatus::Created),
    )
    .await;

    case.upstream_probed(&[B]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.cache_available, b.unneeded_outputs),
        (true, vec!["dev".to_owned()]),
        "after 1: sb(B) cache_available, unneeded_outputs"
    );
    assert!(
        !case.sb(C).await.wanted,
        "after 1: sb(C) is no longer wanted"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn s09_a_parent_turning_available_frees_the_partly_held_input_it_blocked() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        a_builds_with(e1, &["out"])
            .cached_output(B)
            .derivation(B)
            .probed()
            .derivation(C)
            .build_status(BuildStatus::Created)
            .derivation(D)
            .inputs_recorded()
            .entry_point("pkg.d")
            .job()
            .probed()
            .drv_cached()
            .output(D_OUT)
            .depends_on_outputs(B, &["dev"]),
    )
    .await;

    case.upstream_hits(&[(D_OUT, narinfo(&[(D_OUT, "d")]))])
        .await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.cache_available, b.unneeded_outputs),
        (true, vec!["dev".to_owned()]),
        "after 1: sb(B) cache_available, unneeded_outputs"
    );
    assert!(
        case.sb(D).await.cache_available,
        "after 1: sb(D).cache_available"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn s10_a_producer_whose_every_output_our_cache_already_holds_is_not_built() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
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
            .drv_cached()
            .output(B_OUT)
            .cached_output(B)
            .depends_on(C)
            .derivation(C)
            .inputs_recorded()
            .job()
            .drv_cached()
            .output(C_OUT)
            .build_status(BuildStatus::Skipped),
    )
    .await;

    case.upstream_probed(&[B]).await;

    assert!(
        case.sb(B).await.cache_available,
        "after 1: sb(B).cache_available"
    );
    let c = case.sb(C).await;
    assert_eq!(
        (c.status, c.wanted),
        (BuildStatus::Skipped, false),
        "after 1: sb(C) status, wanted"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn s11_a_shared_build_whose_output_our_cache_already_holds_becomes_available_to_fetch_and_an_already_complete_referring_shared_build_outside_the_probe_keeps_zero_missing_runtime_deps_and_stays_fetchable()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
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
            .drv_cached()
            .output(B_OUT)
            .cached_output(B)
            .derivation(D)
            .inputs_recorded()
            .drv_cached()
            .output(D_OUT)
            .cached_output(D)
            .build_status(BuildStatus::Completed)
            .runtime_depends_on(B),
    )
    .await;
    assert_eq!(
        case.closure_state(D).await,
        (true, 0),
        "after the seed: sb(D) fetchable, missing_runtime_deps"
    );

    case.upstream_probed(&[B]).await;

    assert!(
        case.sb(B).await.cache_available,
        "after 1: sb(B).cache_available"
    );
    assert_eq!(
        case.closure_state(D).await,
        (true, 0),
        "after 1: sb(D) fetchable, missing_runtime_deps"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn r3_a_producer_whose_only_stored_output_variant_was_built_by_another_project_worker_is_not_cache_available_and_not_substituted()
 {
    let (other, e1) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        shape()
            .evaluation(other)
            .cached_path(B_OUT, "b")
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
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
            .drv_cached()
            .output(B_OUT)
            .depends_on(C)
            .derivation(C)
            .inputs_recorded()
            .job()
            .drv_cached()
            .output(C_OUT)
            .build_status(BuildStatus::Skipped),
    )
    .await;

    case.upstream_probed(&[B]).await;

    let b = case.sb(B).await;
    assert!(
        !b.cache_available,
        "After 1: only a variant of another project is in the store, so sb(B) isn't cache_available"
    );
    assert_ne!(
        b.status,
        BuildStatus::Substituted,
        "After 1: sb(B) does not have the Substituted status"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn r3_normal_upstream_hit_on_output_built_by_another_project_keeps_substitute_job() {
    let (other, e1) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        shape()
            .evaluation(other)
            .cached_path(B_OUT, "b")
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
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
            .drv_cached()
            .output(B_OUT)
            .depends_on(C)
            .derivation(C)
            .inputs_recorded()
            .job()
            .drv_cached()
            .output(C_OUT)
            .build_status(BuildStatus::Skipped),
    )
    .await;

    case.upstream_hits(&[(B_OUT, narinfo(&[(B_OUT, "b")]))])
        .await;
    case.upstream_probed(&[B]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.cache_available, b.substituted),
        (BuildStatus::Queued, true, false),
        "After 1: sb(B) status, cache_available, substituted"
    );
    assert!(
        case.assigned(e1, B, true).await.is_some(),
        "After 1: a worker claims the Substitute job for B"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn s12_a_missing_output_needed_while_the_fetch_result_is_pending_turns_its_producer_after_the_result()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        a_builds_with(e1, &["out"])
            .derivation(D)
            .inputs_recorded()
            .entry_point("pkg.d")
            .job()
            .drv_cached()
            .output(D_OUT)
            .depends_on_outputs(B, &["dev"]),
    )
    .await;
    upstream_holds(&case, &[(B_OUT, "b")]).await;
    case.assigned(e1, B, true)
        .await
        .expect("a worker claims the passthrough B");
    case.build_started(B).await;
    case.commit_nar(commit_of(B_OUT, "b", &[(B_OUT, "b")]))
        .await;
    case.close_assignment(B).await;
    case.upstream_probed(&[D]).await;

    let turned = case.requeue_needed_outputs().await;

    assert_eq!(turned, 0, "after 1: shared builds asked about again");
    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.cache_available, b.unneeded_outputs),
        (BuildStatus::Building, true, vec!["dev".to_owned()]),
        "after 1: sb(B) keeps the outputs its pending fetch left out"
    );
    case.zero_drift("step 1").await;

    case.build_output(B, true).await;
    case.build_completed(B).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.fetchable),
        (BuildStatus::Substituted, true),
        "after 2: sb(B) status, fetchable without its dev output"
    );
    case.zero_drift("step 2").await;

    let turned = case.requeue_needed_outputs().await;

    assert_eq!(turned, 1, "after 3: shared builds asked about again");
    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.cache_available, b.unneeded_outputs, b.probed),
        (BuildStatus::Created, false, Vec::<String>::new(), false),
        "after 3: sb(B) status, cache_available, unneeded_outputs, probed"
    );
    case.zero_drift("step 3").await;
    case.finish().await;
}

#[tokio::test]
async fn s13_a_producer_whose_unneeded_missing_output_becomes_needed_is_asked_about_again_and_turns_fetchable_from_upstream_instead_of_a_build()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        a_builds_with(e1, &["out"])
            .derivation(D)
            .inputs_recorded()
            .entry_point("pkg.d")
            .job()
            .drv_cached()
            .output(D_OUT)
            .depends_on_outputs(B, &["dev"]),
    )
    .await;
    upstream_holds(&case, &[(B_OUT, "b")]).await;
    case.upstream_hits(&[(B_OUT2, narinfo(&[(B_OUT2, "b-dev")]))])
        .await;
    case.upstream_probed(&[D]).await;

    let turned = case.requeue_needed_outputs().await;

    assert_eq!(turned, 1, "after 1: shared builds asked about again");
    case.zero_drift("step 1").await;

    case.upstream_probed(&[B]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.cache_available, b.unneeded_outputs, b.probed),
        (BuildStatus::Queued, true, Vec::<String>::new(), true),
        "after 2: sb(B) status, cache_available, unneeded_outputs, probed"
    );
    let c = case.sb(C).await;
    assert_eq!(
        (c.status, c.wanted),
        (BuildStatus::Skipped, false),
        "after 2: sb(C) status, wanted"
    );
    case.zero_drift("step 2").await;

    substitute_b(&case, e1, &[(B_OUT, "b"), (B_OUT2, "b-dev")]).await;

    let d = case.sb(D).await;
    assert_eq!(
        (d.status, d.blocking_deps),
        (BuildStatus::Queued, 0),
        "after 3: sb(D) status, blocking_deps"
    );
    case.zero_drift("step 3").await;
    case.finish().await;
}

#[tokio::test]
async fn s14_a_worker_claim_for_the_old_job_that_downloads_only_the_old_output_is_refused_after_the_later_needed_output_is_found_upstream_and_a_claim_downloading_both_outputs_succeeds_and_makes_the_build_ready()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .probed()
            .drv_cached()
            .output(A_OUT)
            .depends_on_outputs(B, &["out"])
            .derivation(B)
            .inputs_recorded()
            .job()
            .drv_cached()
            .output(B_OUT)
            .named_output(B_OUT2, "dev")
            .derivation(D)
            .inputs_recorded()
            .entry_point("pkg.d")
            .job()
            .drv_cached()
            .output(D_OUT)
            .depends_on_outputs(B, &["dev"])
            .derivation(C)
            .inputs_recorded()
            .entry_point("pkg.c")
            .job()
            .drv_cached()
            .output(C_OUT)
            .depends_on(B),
    )
    .await;

    upstream_holds(&case, &[(B_OUT, "b")]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.cache_available, b.unneeded_outputs),
        (BuildStatus::Queued, true, vec!["dev".to_owned()]),
        "after 1: sb(B) status, cache_available, unneeded_outputs"
    );
    case.zero_drift("step 1").await;

    case.upstream_hits(&[(B_OUT2, narinfo(&[(B_OUT2, "b-dev")]))])
        .await;
    case.upstream_probed(&[D]).await;
    case.requeue_needed_outputs().await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.cache_available, b.probed),
        (BuildStatus::Queued, false, true),
        "after 2: sb(B) status, cache_available, probed"
    );
    case.zero_drift("step 2").await;

    case.upstream_hits(&[(C_OUT, narinfo(&[(C_OUT, "c")]))])
        .await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.cache_available, b.unneeded_outputs),
        (BuildStatus::Queued, true, Vec::<String>::new()),
        "after 3: sb(B) status, cache_available, unneeded_outputs"
    );
    case.zero_drift("step 3").await;

    let stale = case
        .claim_substitute_build_with_output_names(e1, B, &["out"])
        .await;

    assert_eq!(stale, None, "after 4: the claim of the old job");
    case.zero_drift("step 4").await;

    substitute_b(&case, e1, &[(B_OUT, "b"), (B_OUT2, "b-dev")]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.fetchable),
        (BuildStatus::Substituted, true),
        "after 5: sb(B) status, fetchable"
    );
    let d = case.sb(D).await;
    assert_eq!(
        (d.status, d.blocking_deps),
        (BuildStatus::Queued, 0),
        "after 5: sb(D) status, blocking_deps"
    );
    case.zero_drift("step 5").await;
    case.finish().await;
}

#[tokio::test]
async fn s15_cached_reference_completes_runtime_closure() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .inputs_recorded()
            .build_status(BuildStatus::Queued)
            .entry_point("pkg.a")
            .job()
            .probed()
            .drv_cached()
            .output(A_OUT)
            .depends_on(D)
            .derivation(D)
            .inputs_recorded()
            .drv_cached()
            .output(D_OUT)
            .cached_output(D)
            .references(&[(B_OUT, "b")])
            .build_status(BuildStatus::Completed)
            .derivation(B)
            .inputs_recorded()
            .job()
            .drv_cached()
            .output(B_OUT)
            .named_output(B_OUT2, "dev")
            .cached_output(B)
            .build_status(BuildStatus::Skipped),
    )
    .await;
    assert_eq!(
        case.closure_state(D).await,
        (true, 0),
        "after the seed: sb(D) fetchable, missing_runtime_deps"
    );
    assert_eq!(
        case.queue_state(A).await,
        (BuildStatus::Queued, 0),
        "after the seed: sb(A) status, blocking_deps"
    );
    case.zero_drift("seed").await;
    case.finish().await;
}

#[tokio::test]
async fn s16_graph_repair_marks_build_completed_when_cache_holds_output_and_queues_waiting_parent()
{
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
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
            .drv_cached()
            .output(B_OUT)
            .cached_output(B),
    )
    .await;
    assert_eq!(
        case.closure_state(B).await,
        (false, 0),
        "after the seed: sb(B) fetchable, missing_runtime_deps"
    );
    assert_eq!(
        case.queue_state(A).await,
        (BuildStatus::Created, 1),
        "after the seed: sb(A) status, blocking_deps"
    );

    case.transition(Transition::Repair {
        scope: RepairScope::Eval(e1),
    })
    .await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.fetchable),
        (BuildStatus::Completed, true),
        "after 1: sb(B) status, fetchable"
    );
    assert_eq!(
        case.queue_state(A).await,
        (BuildStatus::Queued, 0),
        "after 1: sb(A) status, blocking_deps"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn s17_a_complete_producer_whose_unneeded_output_only_another_project_holds_turns_available_and_its_complete_runtime_parent_keeps_zero_missing_runtime_deps()
 {
    let (other, e1) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        shape()
            .evaluation(other)
            .cached_path(B_OUT2, "b-dev")
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .probed()
            .drv_cached()
            .output(A_OUT)
            .depends_on_outputs(B, &["out"])
            .derivation(B)
            .inputs_recorded()
            .job()
            .drv_cached()
            .output(B_OUT)
            .named_output(B_OUT2, "dev")
            .cached_path(B_OUT, "b")
            .derivation(D)
            .inputs_recorded()
            .drv_cached()
            .output(D_OUT)
            .cached_output(D)
            .build_status(BuildStatus::Completed)
            .runtime_depends_on(B),
    )
    .await;
    assert_eq!(
        case.closure_state(D).await,
        (true, 0),
        "after the seed: sb(D) fetchable, missing_runtime_deps"
    );

    case.upstream_probed(&[B]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.cache_available, b.unneeded_outputs),
        (true, vec!["dev".to_owned()]),
        "after 1: sb(B) cache_available, unneeded_outputs"
    );
    assert_eq!(
        case.closure_state(D).await,
        (true, 0),
        "after 1: sb(D) fetchable, missing_runtime_deps"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

fn shared_build_whose_cached_dev_output_references_its_missing_bin_output(
    e1: EvaluationId,
) -> Shape {
    shape()
        .evaluation(e1)
        .evaluation_status(EvaluationStatus::Building)
        .derivation(A)
        .inputs_recorded()
        .entry_point("pkg.a")
        .job()
        .probed()
        .drv_cached()
        .output(A_OUT)
        .depends_on_outputs(B, &["out"])
        .derivation(B)
        .inputs_recorded()
        .job()
        .drv_cached()
        .output(B_OUT)
        .named_output(B_OUT2, "dev")
        .cached_path(B_OUT, "b")
        .cached_path(B_OUT2, "b-dev")
        .references(&[(B_OUT3, "b-bin")])
}

#[tokio::test]
async fn s18_a_cached_output_referencing_a_missing_sibling_turns_unneeded_so_the_shared_build_stays_fetchable_for_its_parent()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shared_build_whose_cached_dev_output_references_its_missing_bin_output(e1)
            .named_output(B_OUT3, "bin"),
    )
    .await;

    case.upstream_probed(&[B]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (
            b.cache_available,
            b.unneeded_outputs,
            b.missing_runtime_deps
        ),
        (true, vec!["bin".to_owned(), "dev".to_owned()], 0),
        "after 1: sb(B) cache_available, unneeded_outputs, missing_runtime_deps"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn s19_the_consistency_check_marks_a_cached_output_referencing_an_unneeded_sibling_unneeded_and_unblocks_the_parent()
 {
    use sea_orm::ConnectionTrait as _;

    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shared_build_whose_cached_dev_output_references_its_missing_bin_output(e1)
            .unneeded_output(B_OUT3, "bin")
            .unneeded_output(B_OUT2, "dev")
            .probed()
            .cache_available()
            .build_status(BuildStatus::Substituted)
            .derivation(A)
            .build_status(BuildStatus::Queued),
    )
    .await;
    let (a, b) = (case.sb(A).await.derivation, case.sb(B).await.derivation);
    case.ctx
        .worker_db
        .execute_unprepared(&format!(
            "UPDATE derivation_build SET unneeded_outputs = '{{bin}}', missing_runtime_deps = 1, \
             fetchable = false WHERE derivation = '{b}'; \
             UPDATE derivation_build SET status = 0, blocking_deps = 1 WHERE derivation = '{a}'"
        ))
        .await
        .expect("the stuck rows the earlier probe wrote");

    let report = case.drift().await;

    assert_eq!(
        report.unneeded_output_extension_count, 1,
        "after 1: {report:?}"
    );
    assert_eq!(
        case.sb(B).await.unneeded_outputs,
        vec!["bin".to_owned(), "dev".to_owned()],
        "after 1: sb(B) unneeded_outputs"
    );
    assert_eq!(
        case.closure_state(B).await,
        (true, 0),
        "after 1: sb(B) fetchable, missing_runtime_deps"
    );
    assert_eq!(
        case.queue_state(A).await,
        (BuildStatus::Queued, 0),
        "after 1: sb(A) status, blocking_deps"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn s20_a_cached_output_referencing_a_stored_unneeded_sibling_stays_needed() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shared_build_whose_cached_dev_output_references_its_missing_bin_output(e1)
            .unneeded_output(B_OUT3, "bin")
            .cached_path(B_OUT3, "b-bin")
            .probed()
            .cache_available()
            .build_status(BuildStatus::Substituted)
            .derivation(A)
            .build_status(BuildStatus::Queued),
    )
    .await;

    assert_eq!(
        case.sb(B).await.unneeded_outputs,
        vec!["bin".to_owned()],
        "after seed: sb(B) unneeded_outputs"
    );
    assert_eq!(
        case.closure_state(B).await,
        (true, 0),
        "after seed: sb(B) fetchable, missing_runtime_deps"
    );
    case.zero_drift("seed").await;
    case.finish().await;
}

fn make_passthrough_test_graph(
    derivations: Shape,
    never_copy: CacheUpstreamId,
    normal: CacheUpstreamId,
    never_copy_active: bool,
) -> Shape {
    derivations
        .into_cache(CacheId::now_v7())
        .upstream(
            never_copy,
            "https://never-copy.example",
            "never-copy-1:key",
            CacheUpstreamKind::Http,
            CacheSubscriptionMode::ReadOnly,
            never_copy_active,
        )
        .upstream(
            normal,
            "https://normal.example",
            "normal-1:key",
            CacheUpstreamKind::Http,
            CacheSubscriptionMode::ReadOnly,
            true,
        )
}

fn upstream_hit(upstream: CacheUpstreamId, references: &[(&str, &str)]) -> UpstreamHit {
    UpstreamHit {
        verified_by: Some(upstream),
        ..narinfo(references)
    }
}

async fn mark_upstream_never_copy(case: &Case, upstream: CacheUpstreamId) {
    case.sql(&format!(
        "UPDATE cache_upstream SET never_copy_to_cache = true WHERE id = '{upstream}'"
    ))
    .await;
}

#[tokio::test]
async fn a_passthrough_held_only_by_a_never_copy_upstream_is_substituted_without_a_job() {
    let e1 = EvaluationId::now_v7();
    let (never_copy, normal) = (CacheUpstreamId::now_v7(), CacheUpstreamId::now_v7());
    let case = Case::start(make_passthrough_test_graph(
        a_builds_with(e1, &["out"]),
        never_copy,
        normal,
        true,
    ))
    .await;
    mark_upstream_never_copy(&case, never_copy).await;

    case.upstream_hits(&[(B_OUT, upstream_hit(never_copy, &[(B_OUT, "b")]))])
        .await;
    case.upstream_probed(&[B]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.substituted, b.fetchable),
        (BuildStatus::Substituted, true, true),
        "sb(B) status, substituted, fetchable"
    );
    assert!(
        case.assigned(e1, B, true).await.is_none(),
        "no worker can claim a job for B"
    );
    assert_eq!(
        case.queue_state(A).await,
        (BuildStatus::Queued, 0),
        "sb(A) status, blocking_deps"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn mixed_passthrough_keeps_a_substitute_job() {
    let e1 = EvaluationId::now_v7();
    let (never_copy, normal) = (CacheUpstreamId::now_v7(), CacheUpstreamId::now_v7());
    let case = Case::start(make_passthrough_test_graph(
        a_builds_with(e1, &["out", "dev"]),
        never_copy,
        normal,
        true,
    ))
    .await;
    mark_upstream_never_copy(&case, never_copy).await;

    case.upstream_hits(&[
        (B_OUT, upstream_hit(never_copy, &[(B_OUT, "b")])),
        (B_OUT2, upstream_hit(normal, &[(B_OUT2, "b-dev")])),
    ])
    .await;
    case.upstream_probed(&[B]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.cache_available, b.substituted),
        (BuildStatus::Queued, true, false),
        "sb(B) status, cache_available, substituted"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn a_skipped_passthrough_becomes_substituted_once_held() {
    let e1 = EvaluationId::now_v7();
    let (never_copy, normal) = (CacheUpstreamId::now_v7(), CacheUpstreamId::now_v7());
    let case = Case::start(make_passthrough_test_graph(
        shape()
            .evaluation(e1)
            .derivation(B)
            .inputs_recorded()
            .job()
            .drv_cached()
            .output(B_OUT)
            .build_status(BuildStatus::Skipped),
        never_copy,
        normal,
        true,
    ))
    .await;
    mark_upstream_never_copy(&case, never_copy).await;
    assert_eq!(case.sb(B).await.status, BuildStatus::Skipped, "before");

    case.upstream_hits(&[(B_OUT, upstream_hit(never_copy, &[(B_OUT, "b")]))])
        .await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.substituted, b.fetchable),
        (BuildStatus::Substituted, true, true),
        "sb(B) status, substituted, fetchable"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn queued_passthrough_keeps_job_when_upstream_holds_outputs() {
    let e1 = EvaluationId::now_v7();
    let (never_copy, normal) = (CacheUpstreamId::now_v7(), CacheUpstreamId::now_v7());
    let case = Case::start(make_passthrough_test_graph(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .probed()
            .drv_cached()
            .output(A_OUT)
            .depends_on(B)
            .derivation(B)
            .job()
            .output(B_OUT)
            .named_output(B_OUT2, "dev")
            .cache_available()
            .build_status(BuildStatus::Queued)
            .verified_by(normal),
        never_copy,
        normal,
        true,
    ))
    .await;
    mark_upstream_never_copy(&case, never_copy).await;
    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.cache_available),
        (BuildStatus::Queued, true),
        "before: sb(B) status, cache_available"
    );

    case.upstream_hits(&[
        (B_OUT, upstream_hit(never_copy, &[(B_OUT, "b")])),
        (B_OUT2, upstream_hit(never_copy, &[(B_OUT2, "b-dev")])),
    ])
    .await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.substituted, b.fetchable),
        (BuildStatus::Queued, false, false),
        "sb(B) status, substituted, fetchable"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn an_inactive_never_copy_upstream_holds_nothing() {
    let e1 = EvaluationId::now_v7();
    let (never_copy, normal) = (CacheUpstreamId::now_v7(), CacheUpstreamId::now_v7());
    let case = Case::start(make_passthrough_test_graph(
        a_builds_with(e1, &["out"]),
        never_copy,
        normal,
        false,
    ))
    .await;
    mark_upstream_never_copy(&case, never_copy).await;

    case.upstream_hits(&[(B_OUT, upstream_hit(never_copy, &[(B_OUT, "b")]))])
        .await;
    case.upstream_probed(&[B]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.cache_available, b.substituted, b.fetchable),
        (BuildStatus::Queued, true, false, false),
        "sb(B) status, cache_available, substituted, fetchable"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn the_db_ripple_counts_a_held_output_as_present() {
    let e1 = EvaluationId::now_v7();
    let (never_copy, normal) = (CacheUpstreamId::now_v7(), CacheUpstreamId::now_v7());
    let case = Case::start(make_passthrough_test_graph(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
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
            .drv_cached()
            .output(B_OUT)
            .runtime_depends_on(C)
            .derivation(C)
            .inputs_recorded()
            .job()
            .drv_cached()
            .output(C_OUT)
            .derivation(D)
            .inputs_recorded()
            .drv_cached()
            .output(D_OUT)
            .cached_output(D)
            .build_status(BuildStatus::Completed)
            .runtime_depends_on(B),
        never_copy,
        normal,
        true,
    ))
    .await;
    mark_upstream_never_copy(&case, never_copy).await;
    assert_eq!(
        (case.closure_state(B).await, case.closure_state(D).await),
        ((false, 1), (false, 1)),
        "before: sb(B) and sb(D) fetchable, missing_runtime_deps"
    );

    case.upstream_hits(&[
        (
            B_OUT,
            upstream_hit(never_copy, &[(B_OUT, "b"), (C_OUT, "c")]),
        ),
        (C_OUT, upstream_hit(never_copy, &[(C_OUT, "c")])),
    ])
    .await;
    case.upstream_probed(&[B, C]).await;

    assert_eq!(
        (case.sb(C).await.status, case.sb(B).await.status),
        (BuildStatus::Substituted, BuildStatus::Substituted),
        "sb(C) and sb(B) status"
    );
    assert_eq!(
        (case.closure_state(B).await, case.closure_state(D).await),
        ((true, 0), (true, 0)),
        "sb(B) and sb(D) fetchable, missing_runtime_deps"
    );
    assert_eq!(
        case.queue_state(A).await,
        (BuildStatus::Queued, 0),
        "sb(A) status, blocking_deps"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

async fn substituted_with_missing_man_output(
    e1: EvaluationId,
    extend: impl FnOnce(Shape) -> Shape,
) -> Case {
    let case = Case::start(extend(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .drv_cached()
            .output(A_OUT)
            .depends_on(B)
            .derivation(B)
            .inputs_recorded()
            .job()
            .drv_cached()
            .output(B_OUT)
            .unneeded_output(B_OUT2, "man")
            .cached_path(B_OUT, "b")
            .probed()
            .cache_available()
            .build_status(BuildStatus::Substituted),
    ))
    .await;
    let a_references = [(A_OUT, "a"), (B_OUT2, "b-man")];
    case.upstream_hits(&[(A_OUT, narinfo(&a_references))]).await;
    case.upstream_probed(&[A]).await;
    case.assigned(e1, A, true)
        .await
        .expect("a worker claims the substitution of A");
    case.build_started(A).await;
    case.commit_nar(commit_of(A_OUT, "a", &a_references)).await;
    case.build_output(A, true).await;
    case.build_completed(A).await;
    case.stream_completed(e1).await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.missing_runtime_deps),
        (BuildStatus::Substituted, 1),
        "after the substitution: sb(A) status, missing_runtime_deps"
    );
    assert_eq!(
        case.evaluation_status(e1).await,
        EvaluationStatus::Building,
        "after the substitution: the evaluation waits for the man output of B"
    );
    case.zero_drift("the substitution").await;
    case
}

async fn cached_build_starts_rebuild_of_dep_with_missing_man_output(
    e1: EvaluationId,
    extend: impl FnOnce(Shape) -> Shape,
) -> Case {
    let case = substituted_with_missing_man_output(e1, extend).await;
    case.requeue_needed_outputs().await;
    case.assigned(e1, B, false)
        .await
        .expect("a worker claims the rebuild of B");
    case.build_started(B).await;
    case
}

#[tokio::test]
async fn s21_a_cached_entry_point_referencing_a_missing_unneeded_dependency_output_stays_building_until_dependency_rebuild()
 {
    let e1 = EvaluationId::now_v7();
    let case = cached_build_starts_rebuild_of_dep_with_missing_man_output(e1, identity).await;

    for (hash, package) in [(B_OUT, "b"), (B_OUT2, "b-man")] {
        case.commit_nar(commit_of(hash, package, &[(hash, package)]))
            .await;
    }
    case.build_completed(B).await;

    assert_eq!(
        case.closure_state(A).await,
        (true, 0),
        "after 1: sb(A) fetchable, missing_runtime_deps"
    );
    assert_eq!(
        case.evaluation_status(e1).await,
        EvaluationStatus::Completed,
        "after 1: evaluation status"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn s22_cached_entry_point_fails_when_dependency_rebuild_fails() {
    let e1 = EvaluationId::now_v7();
    let case = cached_build_starts_rebuild_of_dep_with_missing_man_output(e1, identity).await;

    case.build_failed(B, BuildFailureKind::Permanent, &[]).await;

    assert_eq!(
        case.evaluation_status(e1).await,
        EvaluationStatus::Failed,
        "after 1: evaluation status"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn s23_periodic_graph_repair_marks_entry_point_dependency_failed_and_fails_evaluation_when_dependency_fails()
 {
    let e1 = EvaluationId::now_v7();
    let case = substituted_with_missing_man_output(e1, identity).await;
    case.requeue_needed_outputs().await;
    let b = case.db.id_of(B).await;
    case.sql(&format!(
        "UPDATE derivation_build SET status = 4, attempt = 100 WHERE derivation = '{b}'"
    ))
    .await;

    case.transition(Transition::Repair {
        scope: RepairScope::Unstick(e1),
    })
    .await;

    assert_eq!(
        case.status(A).await,
        BuildStatus::DependencyFailed,
        "after 1: sb(A).status"
    );
    assert_eq!(
        case.evaluation_status(e1).await,
        EvaluationStatus::Failed,
        "after 1: evaluation status"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn s24_entry_point_fails_when_substituted_dependency_has_missing_output_and_rebuild_fails() {
    let e1 = EvaluationId::now_v7();
    let case = cached_build_starts_rebuild_of_dep_with_missing_man_output(e1, |shape| {
        shape
            .derivation(D)
            .inputs_recorded()
            .entry_point("pkg.d")
            .job()
            .drv_cached()
            .output(D_OUT)
            .depends_on(A)
    })
    .await;

    case.build_failed(B, BuildFailureKind::Permanent, &[]).await;

    assert_eq!(
        (case.status(A).await, case.status(D).await),
        (BuildStatus::DependencyFailed, BuildStatus::DependencyFailed),
        "after 1: sb(A).status, sb(D).status"
    );
    assert_eq!(
        case.evaluation_status(e1).await,
        EvaluationStatus::Failed,
        "after 1: evaluation status"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn s25_missing_output_fails_without_repair_pass() {
    let e1 = EvaluationId::now_v7();
    let case = substituted_with_missing_man_output(e1, |shape| {
        shape
            .depends_on(C)
            .derivation(C)
            .inputs_recorded()
            .job()
            .drv_cached()
            .output(C_OUT)
            .build_status(BuildStatus::Skipped)
    })
    .await;
    case.requeue_needed_outputs().await;
    let (b, c) = (case.db.id_of(B).await, case.db.id_of(C).await);
    case.sql(&format!(
        "UPDATE derivation_build SET status = 0, cache_available = false WHERE derivation = '{b}'; \
         UPDATE derivation_build SET status = 1, wanted = true WHERE derivation = '{c}'"
    ))
    .await;
    case.assigned(e1, C, false)
        .await
        .expect("a worker claims the build of C");
    case.build_started(C).await;

    case.build_failed(C, BuildFailureKind::Permanent, &[]).await;

    assert_eq!(
        (case.status(A).await, case.status(B).await),
        (BuildStatus::DependencyFailed, BuildStatus::DependencyFailed),
        "after 1: sb(A).status, sb(B).status"
    );
    assert_eq!(
        case.evaluation_status(e1).await,
        EvaluationStatus::Failed,
        "after 1: evaluation status"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}
