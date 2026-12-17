/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;

use gradient_entity::build::BuildStatus;
use gradient_entity::build_attempt::{AttemptFailureReason, AttemptOutcome};
use gradient_entity::cache_upstream::CacheUpstreamKind;
use gradient_entity::derivation_dependency;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{CacheId, CacheUpstreamId, DerivationId, EvaluationId};
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_fixtures::database::TestDependencyLink;
use gradient_fixtures::shape::{Shape, shape};

use super::{
    A, A_OUT, A_OUT2, B, B_OUT, B_OUT2, C, C_OUT, Case, D, D_OUT, F_OUT, F1, F2, R, R_OUT,
    UNKNOWN_OUT, X, X_OUT, as_set, drv, narinfo, with_attr, with_output,
};
use crate::messages::UpstreamHit;
use crate::test_ctx::Batch;

async fn chain_batch(case: &Case, evaluation: EvaluationId, chain: &[(&str, &str)]) -> Batch {
    let mut derivations = Vec::new();
    for (derivation_index, (path, output)) in chain.iter().enumerate() {
        let next_derivation_paths: Vec<&str> = chain
            .get(derivation_index + 1)
            .map(|(next, _)| *next)
            .into_iter()
            .collect();
        derivations.push(with_output(drv(path, &next_derivation_paths), output));
    }
    derivations[0] = with_attr(derivations[0].clone(), "pkg.top");
    case.tasked(evaluation, derivations).await
}

async fn assert_shared_builds_probed_and_wanted(case: &Case, paths: &[&str]) {
    for path in paths {
        let build = case.sb(path).await;
        assert!(
            build.probed && build.wanted,
            "{path}: probed and wanted after one walk"
        );
    }
}

#[tokio::test]
async fn an_evaluation_without_upstreams_has_all_builds_wanted_after_one_recompute() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .derivation(X)
            .job()
            .drv_cached()
            .build_status(BuildStatus::Skipped),
    )
    .await;
    let chain = [(A, A_OUT), (B, B_OUT), (C, C_OUT), (D, D_OUT), (X, X_OUT)];

    case.walk(chain_batch(&case, e1, &chain).await).await;

    assert_shared_builds_probed_and_wanted(&case, &[A, B, C, D, X]).await;
    assert_eq!(case.probe_requests(), BTreeSet::new(), "probe requests");
    assert_eq!(case.queue_state(X).await.0, BuildStatus::Queued, "sb(X)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn a_build_shared_by_a_no_upstream_and_an_upstream_evaluation_keeps_todays_semantics() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        shape()
            .evaluation(e2)
            .with_http_upstream()
            .derivation(B)
            .job()
            .build_status(BuildStatus::Skipped)
            .evaluation(e1),
    )
    .await;

    case.walk(chain_batch(&case, e1, &[(A, A_OUT), (B, B_OUT)]).await)
        .await;

    assert!(case.sb(A).await.probed, "sb(A).probed");
    assert!(!case.sb(B).await.probed, "sb(B).probed");
    let b = case.db.id_of(B).await;
    assert!(case.probe_requests().contains(&b), "probe requests hold B");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn upstreams_with_credentials_inactive_or_over_gradient_proto_count_as_no_upstream() {
    let e1 = EvaluationId::now_v7();
    let with_credential = CacheUpstreamId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .into_cache(CacheId::now_v7())
            .upstream(
                with_credential,
                "https://credential.example",
                "credential-1:key",
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadOnly,
                true,
            )
            .upstream(
                CacheUpstreamId::now_v7(),
                "https://inactive.example",
                "inactive-1:key",
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadOnly,
                false,
            )
            .upstream(
                CacheUpstreamId::now_v7(),
                "https://proto.example",
                "proto-1:key",
                CacheUpstreamKind::GradientProto,
                CacheSubscriptionMode::ReadOnly,
                true,
            ),
    )
    .await;
    case.sql(&format!(
        "UPDATE cache_upstream SET encrypted_credential = 'c2VjcmV0' WHERE id = '{with_credential}'"
    ))
    .await;

    case.walk(chain_batch(&case, e1, &[(A, A_OUT), (B, B_OUT), (C, C_OUT)]).await)
        .await;

    assert_shared_builds_probed_and_wanted(&case, &[A, B, C]).await;
    assert_eq!(case.probe_requests(), BTreeSet::new(), "probe requests");
    case.zero_drift("step 1").await;
    case.finish().await;
}

async fn hit_on_a(case: &Case) -> BTreeSet<DerivationId> {
    case.upstream_hits(&[(A_OUT, narinfo(&[(A_OUT, "a")]))])
        .await
}

fn entry_point_without_a_probe_answer(evaluation: EvaluationId) -> Shape {
    shape()
        .evaluation(evaluation)
        .derivation(A)
        .inputs_recorded()
        .entry_point("pkg.a")
        .job()
        .output(A_OUT)
        .depends_on(B)
        .runtime_depends_on(R)
        .derivation(B)
        .inputs_recorded()
        .job()
        .output(B_OUT)
        .build_status(BuildStatus::Skipped)
        .derivation(R)
        .inputs_recorded()
        .job()
        .output(R_OUT)
}

#[tokio::test]
async fn p01_a_hit_stores_the_narinfo_adds_runtime_edges_and_queues_the_passthrough() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .output(A_OUT)
            .depends_on(B)
            .derivation(B)
            .inputs_recorded()
            .job()
            .output(B_OUT)
            .build_status(BuildStatus::Skipped),
    )
    .await;

    let gv = case.gv(e1).await;
    let hit = UpstreamHit {
        deriver: Some(A.to_owned()),
        ..narinfo(&[(A_OUT, "a"), (B_OUT, "b")])
    };

    let gained = case.upstream_hits(&[(A_OUT, hit)]).await;

    let out = case.output_of(A, "out").await;
    let stored = case.output_stored(A, "out").await;
    assert_eq!(
        (
            out.external_url.as_deref(),
            out.nar_hash.as_deref(),
            out.file_hash.as_deref(),
            out.file_size,
            out.nar_size,
            stored
        ),
        (Some("u"), Some("nh"), Some("fh"), Some(1), Some(2), false),
        "after 1: output(A,out) url, nar_hash, file_hash, file_size, nar_size, stored"
    );

    let references = format!("{A_OUT}-a {B_OUT}-b");
    assert_eq!(out.references, Some(references), "after 1: references_list");
    let kind = case.dependency_link(A, B).await;
    assert_eq!(
        kind,
        Some(TestDependencyLink::Both),
        "after 1: edge(A,B).kind"
    );
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.cache_available, a.probed, a.wanted),
        (BuildStatus::Queued, true, false, true),
        "after 1: sb(A) status, cache_available, probed, wanted"
    );

    assert_eq!(
        (a.blocking_deps, a.missing_runtime_deps, a.fetchable),
        (1, 1, false),
        "after 1: sb(A) blocking_deps, missing_runtime_deps, fetchable"
    );

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.attempt, b.wanted, b.probed),
        (BuildStatus::Created, 0, true, false),
        "after 1: sb(B) status, attempt, wanted, probed"
    );

    let wanted = case.ids(&[B]).await;
    assert!(gained.is_superset(&wanted), "after 1: result: {gained:?}");
    assert!(case.gv(e1).await > gv, "after 1: gv(E1) rose");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [2, 2, 0, 1, 0], "after 1: counters(E1)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn p02_cache_available_needs_every_output_and_the_second_hit_supplies_it() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .output(A_OUT)
            .named_output(A_OUT2, "dev"),
    )
    .await;

    hit_on_a(&case).await;

    let out = case.output_of(A, "out").await.external_url;
    assert!(out.is_some(), "after 1: output(A,out).external_url");
    let dev = case.output_of(A, "dev").await.external_url;
    assert_eq!(dev, None, "after 1: output(A,dev).external_url");
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.cache_available, a.wanted),
        (BuildStatus::Created, false, true),
        "after 1: sb(A) status, cache_available, wanted"
    );

    case.zero_drift("step 1").await;

    let second = narinfo(&[(A_OUT2, "a-dev"), (A_OUT, "a")]);
    case.upstream_hits(&[(A_OUT2, second)]).await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.cache_available, a.missing_runtime_deps),
        (BuildStatus::Queued, true, 1),
        "after 2: sb(A) status, cache_available, missing_runtime_deps (answers Q5)"
    );

    case.zero_drift("step 2").await;

    case.upstream_probed(&[A]).await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.probed),
        (BuildStatus::Queued, true),
        "after 3: sb(A) status, probed (answers Q5)"
    );

    case.zero_drift("step 3").await;
    case.finish().await;
}

#[tokio::test]
async fn p03_a_hit_on_a_terminal_success_build_changes_nothing() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .probed()
            .drv_cached()
            .output(A_OUT)
            .build_status(BuildStatus::Completed)
            .cached_output(A),
    )
    .await;

    let gv = case.gv(e1).await;

    let gained = hit_on_a(&case).await;

    let url = case.output_of(A, "out").await.external_url;
    assert_eq!(url, None, "after 1: output(A,out).external_url");
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.cache_available, a.fetchable),
        (BuildStatus::Completed, false, true),
        "after 1: sb(A) status, cache_available, fetchable"
    );

    assert!(gained.is_empty(), "after 1: result == []: {gained:?}");
    assert_eq!(case.gv(e1).await, gv, "after 1: gv(E1) unchanged");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn p04_a_hit_turns_a_failed_build_into_a_passthrough_that_queues_after_its_retry() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(C)
            .inputs_recorded()
            .entry_point("pkg.c")
            .job()
            .probed()
            .drv_cached()
            .output(C_OUT)
            .build_status(BuildStatus::Queued)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .probed()
            .output(A_OUT)
            .build_status(BuildStatus::FailedPermanent)
            .attempt(
                AttemptOutcome::Failed,
                Some(AttemptFailureReason::BuilderNonzero),
            )
            .depends_on(B)
            .derivation(B)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .build_status(BuildStatus::Skipped),
    )
    .await;

    hit_on_a(&case).await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.cache_available, a.wanted),
        (BuildStatus::FailedPermanent, true, false),
        "after 1: sb(A) status, cache_available, wanted"
    );

    let b = case.sb(B).await.status;
    assert_eq!(b, BuildStatus::Skipped, "after 1: sb(B).status");
    case.zero_drift("step 1").await;

    case.retry_build(e1, A).await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.cache_available, a.attempt),
        (BuildStatus::Queued, true, 0),
        "after 2: sb(A) status, cache_available, attempt"
    );

    let job = case.job(e1, A).await.expect("after 2: build_job(E1,A)");
    assert!(!job.aborted, "after 2: build_job(E1,A).aborted: {job:?}");

    let b = case.sb(B).await.status;
    assert_eq!(b, BuildStatus::Skipped, "after 2: sb(B).status");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [3, 2, 0, 2, 0], "after 2: counters(E1)");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn p05_a_miss_makes_the_build_a_builder_and_thaws_its_build_inputs() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(entry_point_without_a_probe_answer(e1)).await;
    let (gv, r) = (case.gv(e1).await, case.sb(R).await);

    let gained = case.upstream_probed(&[A]).await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.probed, a.status, a.blocking_deps),
        (true, BuildStatus::Created, 1),
        "after 1: sb(A) probed, status, blocking_deps (answers X1)"
    );

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.attempt, b.wanted, b.probed),
        (BuildStatus::Created, 0, true, false),
        "after 1: sb(B) status, attempt, wanted, probed"
    );

    assert_eq!(case.sb(R).await, r, "after 1: sb(R) unchanged");
    let wanted = case.ids(&[B]).await;
    assert!(gained.is_superset(&wanted), "after 1: result: {gained:?}");
    assert!(case.gv(e1).await > gv, "after 1: gv(E1) rose");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [3, 3, 0, 0, 0], "after 1: counters(E1)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn p06_answering_an_already_probed_build_changes_nothing() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(entry_point_without_a_probe_answer(e1)).await;

    case.upstream_probed(&[A]).await;

    case.zero_drift("step 1").await;
    let (gv, rows) = (case.gv(e1).await, case.rows().await);

    let gained = case.upstream_probed(&[A]).await;

    assert!(gained.is_empty(), "after 2: result == []: {gained:?}");
    assert_eq!(case.gv(e1).await, gv, "after 2: gv(E1) as after 1");
    assert_eq!(case.rows().await, rows, "after 2: all rows as after 1");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn p07_hits_and_probed_end_in_the_same_state_in_either_order() {
    for hit_first in [true, false] {
        let e1 = EvaluationId::now_v7();
        let case = Case::start(
            shape()
                .evaluation(e1)
                .derivation(A)
                .inputs_recorded()
                .entry_point("pkg.a")
                .job()
                .output(A_OUT)
                .depends_on(B)
                .derivation(B)
                .inputs_recorded()
                .job()
                .probed()
                .drv_cached()
                .output(B_OUT)
                .build_status(BuildStatus::Skipped),
        )
        .await;

        if hit_first {
            hit_on_a(&case).await;
            case.zero_drift("variant a step 1").await;
            case.upstream_probed(&[A]).await;
        } else {
            case.upstream_probed(&[A]).await;

            let (a, b) = (case.sb(A).await, case.sb(B).await);
            assert_eq!(
                (b.status, b.wanted),
                (BuildStatus::Queued, true),
                "variant b after 1: sb(B) status, wanted"
            );

            assert_eq!(
                (a.status, a.probed),
                (BuildStatus::Created, true),
                "variant b after 1: sb(A) status, probed"
            );

            case.zero_drift("variant b step 1").await;
            hit_on_a(&case).await;
        }

        let (a, b) = (case.sb(A).await, case.sb(B).await);
        assert_eq!(
            (a.status, a.cache_available, a.probed, a.blocking_deps),
            (BuildStatus::Queued, true, true, 1),
            "after 2, hit first {hit_first}: sb(A) status, cache_available, probed, blocking_deps"
        );

        assert_eq!(
            (b.status, b.wanted, b.attempt),
            (BuildStatus::Skipped, false, 0),
            "after 2, hit first {hit_first}: sb(B) status, wanted, attempt"
        );

        let counters = case.counters(e1).await;
        assert_eq!(
            counters,
            [2, 1, 0, 1, 0],
            "after 2, hit first {hit_first}: counters(E1)"
        );

        case.zero_drift("step 2").await;
        case.finish().await;
    }
}

#[tokio::test]
async fn p08_a_probe_answer_leaves_a_stub_unprobed_until_its_walk_is_answered() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .with_http_upstream()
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
            .drv_cached(),
    )
    .await;

    let outputs = case.rows().await["derivation_output"].clone();

    let gained = case
        .upstream_hits(&[(B_OUT, narinfo(&[(B_OUT, "b")]))])
        .await;

    assert!(gained.is_empty(), "after 1: result == []: {gained:?}");
    assert_eq!(
        case.rows().await["derivation_output"],
        outputs,
        "after 1: no output row changed"
    );

    case.zero_drift("step 1").await;

    let gained = case.upstream_probed(&[B]).await;

    let probed = case.sb(B).await.probed;
    assert!(
        !probed,
        "after 2: sb(B).probed, a stub has no outputs to ask for"
    );
    assert!(gained.is_empty(), "after 2: result == []: {gained:?}");
    case.zero_drift("step 2").await;

    let walked = vec![with_output(drv(B, &[]), B_OUT)];
    let report = case.walk(case.tasked(e1, walked).await).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.probed, b.wanted),
        (BuildStatus::Created, false, true),
        "after 3: sb(B) status, probed, wanted"
    );
    assert_eq!(
        as_set(&report.to_probe),
        case.ids(&[B]).await,
        "after 3: report.to_probe"
    );
    case.zero_drift("step 3").await;

    case.upstream_probed(&[B]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.probed),
        (BuildStatus::Queued, true),
        "after 4: sb(B) status, probed"
    );
    case.zero_drift("step 4").await;
    case.finish().await;
}

#[tokio::test]
async fn p09_cache_hit_twin_refs_missing_output() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .output(A_OUT)
            .derivation(F1)
            .inputs_recorded()
            .job()
            .output(F_OUT)
            .build_status(BuildStatus::Skipped)
            .derivation(F2)
            .inputs_recorded()
            .job()
            .output(F_OUT)
            .build_status(BuildStatus::Skipped),
    )
    .await;

    let references = [(A_OUT, "a"), (F_OUT, "f"), (UNKNOWN_OUT, "unknown")];

    let gained = case.upstream_hits(&[(A_OUT, narinfo(&references))]).await;

    for producer in [F1, F2] {
        let kind = case.dependency_link(A, producer).await;
        assert_eq!(
            kind,
            Some(TestDependencyLink::Runtime),
            "after 1: edge(A,{producer}).kind"
        );
    }

    let edges = case.db.rows::<derivation_dependency::Entity>().await.len();
    assert_eq!(edges, 0, "after 1: no build edge");
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.cache_available, a.missing_runtime_deps),
        (BuildStatus::Queued, true, 1),
        "after 1: sb(A) status, cache_available, missing_runtime_deps (answers Q7)"
    );

    let mut producers = Vec::new();
    for producer in [F1, F2] {
        let build = case.sb(producer).await;
        producers.push((build.status, build.wanted, build.attempt));
    }
    producers.sort_by_key(|(_, wanted, _)| !wanted);
    assert_eq!(
        producers,
        [
            (BuildStatus::Created, true, 0),
            (BuildStatus::Skipped, false, 0)
        ],
        "after 1: one producer of F_OUT is wanted"
    );
    let wanted: Vec<_> = case
        .ids(&[F1, F2])
        .await
        .into_iter()
        .filter(|id| gained.contains(id))
        .collect();
    assert_eq!(wanted.len(), 1, "after 1: result: {gained:?}");
    case.zero_drift("step 1").await;

    case.upstream_probed(&[A]).await;

    let a = case.sb(A).await.status;
    assert_eq!(a, BuildStatus::Queued, "after 2: sb(A).status (answers Q7)");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn p10_a_hit_on_an_output_in_our_cache_writes_nothing_and_makes_no_passthrough() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .output(A_OUT)
            .cached_output(A),
    )
    .await;

    let gained = hit_on_a(&case).await;

    let url = case.output_of(A, "out").await.external_url;
    assert_eq!(url, None, "after 1: output(A,out).external_url");
    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.cache_available, a.probed),
        (BuildStatus::Created, false, false),
        "after 1: sb(A) status, cache_available, probed"
    );

    assert!(gained.is_empty(), "after 1: result == []: {gained:?}");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn p11_a_new_evaluation_asks_the_upstream_caches_again_about_a_miss_older_than_an_hour() {
    for (age, asks_again) in [
        (chrono::Duration::hours(2), true),
        (chrono::Duration::minutes(10), false),
    ] {
        let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
        let now = chrono::Utc::now().naive_utc();
        let case = Case::start(
            shape()
                .evaluation(e1)
                .evaluation_option(|e| e.created_at = now - chrono::Duration::hours(3))
                .evaluation_status(EvaluationStatus::Failed)
                .derivation(A)
                .inputs_recorded()
                .entry_point("pkg.a")
                .job()
                .probed()
                .drv_cached()
                .output(A_OUT)
                .build_status(BuildStatus::FailedPermanent)
                .attempt(
                    AttemptOutcome::Failed,
                    Some(AttemptFailureReason::BuilderNonzero),
                )
                .evaluation(e2)
                .evaluation_status(EvaluationStatus::EvaluatingDerivation)
                .derivation(A)
                .entry_point("pkg.a")
                .job(),
        )
        .await;
        case.override_sb(A, |build| build.probed_at = Some(now - age))
            .await;

        case.stream_completed(e2).await;

        let a = case.sb(A).await;
        assert_eq!(
            (a.status == BuildStatus::FailedPermanent, a.probed),
            (false, !asks_again),
            "after 1 ({age}): sb(A) still failed, probed"
        );
        case.zero_drift("step 1").await;
        case.finish().await;
    }
}

#[tokio::test]
async fn p12_a_runtime_reference_asks_again_about_a_miss_older_than_the_evaluation_before_building_below_it()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .output(A_OUT)
            .derivation(B)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .depends_on(C)
            .build_status(BuildStatus::Skipped)
            .derivation(C)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(C_OUT)
            .build_status(BuildStatus::Skipped),
    )
    .await;
    let before_e1 = gradient_fixtures::test_date() - chrono::Duration::days(1);
    case.override_sb(B, |build| build.probed_at = Some(before_e1))
        .await;

    let gained = case
        .upstream_hits(&[(A_OUT, narinfo(&[(A_OUT, "a"), (B_OUT, "b")]))])
        .await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.wanted, b.probed),
        (true, false),
        "after 1: sb(B) wanted, probed"
    );
    let c = case.sb(C).await;
    assert_eq!(
        (c.status, c.wanted),
        (BuildStatus::Skipped, false),
        "after 1: sb(C) status, wanted"
    );
    assert!(
        gained.is_superset(&case.ids(&[B]).await),
        "after 1: result asks about B again: {gained:?}"
    );
    case.zero_drift("step 1").await;

    case.upstream_probed(&[B]).await;

    let c = case.sb(C).await;
    assert_eq!(
        (c.status, c.wanted),
        (BuildStatus::Queued, true),
        "after 2: sb(C) status, wanted"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

fn entry_point_with_skipped_build_input_chain_without_probe_answers(
    evaluation: EvaluationId,
) -> Shape {
    shape()
        .evaluation(evaluation)
        .derivation(A)
        .inputs_recorded()
        .entry_point("pkg.a")
        .job()
        .output(A_OUT)
        .depends_on(B)
        .derivation(B)
        .inputs_recorded()
        .job()
        .output(B_OUT)
        .depends_on(C)
        .build_status(BuildStatus::Skipped)
        .derivation(C)
        .inputs_recorded()
        .job()
        .output(C_OUT)
        .build_status(BuildStatus::Skipped)
}

#[tokio::test]
async fn p13_upstream_binary_cache_miss_for_entry_build_then_middle_build_gains_next_build_input_after_each_answer_and_reports_zero_drift()
 {
    let e1 = EvaluationId::now_v7();
    let case =
        Case::start(entry_point_with_skipped_build_input_chain_without_probe_answers(e1)).await;

    case.upstream_probed(&[A]).await;

    assert_eq!(
        (case.sb(B).await.wanted, case.sb(C).await.wanted),
        (true, false),
        "sb(B) needed after 1, sb(C) not needed"
    );
    case.zero_drift("step 1").await;

    case.upstream_probed(&[B]).await;

    assert!(case.sb(C).await.wanted, "After 2: sb(C) requested");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn p14_a_reference_to_a_path_nobody_produces_or_stores_is_not_missing() {
    let case = Case::start(
        shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .output(A_OUT),
    )
    .await;

    case.upstream_hits(&[(A_OUT, narinfo(&[(A_OUT, "a"), (UNKNOWN_OUT, "unknown")]))])
        .await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.cache_available, a.missing_runtime_deps),
        (true, 0),
        "sb(A) cache_available, missing_runtime_deps"
    );
    let references = case
        .count(&format!(
            "SELECT count(*) FROM store_path_reference WHERE referenced = '{UNKNOWN_OUT}'"
        ))
        .await;
    assert_eq!(references, 1, "the reference to the unknown path is kept");
    let missing = case
        .count(&format!(
            "SELECT count(*) FROM path_closure_completeness \
             WHERE hash = '{UNKNOWN_OUT}' AND is_missing"
        ))
        .await;
    assert_eq!(missing, 0, "the unknown path is not missing");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn p15_a_reference_into_a_stub_with_an_unstored_unneeded_output_completes_without_wanting_the_stub()
 {
    let case = Case::start(
        shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .output(A_OUT)
            .derivation(B)
            .job()
            .output(B_OUT)
            .cached_output(B)
            .unneeded_output(B_OUT2, "dev")
            .build_status(BuildStatus::Skipped),
    )
    .await;

    case.upstream_hits(&[(A_OUT, narinfo(&[(A_OUT, "a"), (B_OUT, "b")]))])
        .await;

    assert!(!case.derivation(B).await.inputs_recorded, "B is a stub");
    let a = case.sb(A).await;
    assert_eq!(
        (a.cache_available, a.missing_runtime_deps),
        (true, 0),
        "sb(A) cache_available, missing_runtime_deps"
    );
    let b = case.sb(B).await;
    assert_eq!(
        (b.wanted, b.missing_runtime_deps),
        (false, 0),
        "sb(B) wanted, missing_runtime_deps"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn a_normal_upstream_hit_does_not_replace_a_never_copy_record() {
    let (never_copy, normal) = (CacheUpstreamId::now_v7(), CacheUpstreamId::now_v7());
    let second_never_copy_cache_id = CacheUpstreamId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(EvaluationId::now_v7())
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .output(A_OUT)
            .into_cache(CacheId::now_v7())
            .upstream(
                never_copy,
                "https://never-copy.example",
                "never-copy-1:key",
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadOnly,
                true,
            )
            .upstream(
                normal,
                "https://normal.example",
                "normal-1:key",
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadOnly,
                true,
            )
            .upstream(
                second_never_copy_cache_id,
                "https://second-never-copy.example",
                "second-never-copy-1:key",
                CacheUpstreamKind::Http,
                CacheSubscriptionMode::ReadOnly,
                true,
            ),
    )
    .await;
    case.sql(&format!(
        "UPDATE cache_upstream SET never_copy_to_cache = true \
         WHERE id IN ('{never_copy}', '{second_never_copy_cache_id}')"
    ))
    .await;
    let make_upstream_hit = |upstream: CacheUpstreamId, url: &str| UpstreamHit {
        url: Some(url.into()),
        verified_by: Some(upstream),
        ..narinfo(&[])
    };
    let read_output_url_and_verifier_id = || async {
        let out = case.output_of(A, "out").await;
        (out.external_url, out.verified_by_upstream)
    };

    case.upstream_hits(&[(A_OUT, make_upstream_hit(normal, "normal"))])
        .await;
    case.upstream_hits(&[(A_OUT, make_upstream_hit(never_copy, "never-copy"))])
        .await;
    assert_eq!(
        read_output_url_and_verifier_id().await,
        (Some("never-copy".into()), Some(never_copy)),
        "a never-copy hit replaces a normal record"
    );

    case.upstream_hits(&[(A_OUT, make_upstream_hit(normal, "normal"))])
        .await;
    assert_eq!(
        read_output_url_and_verifier_id().await,
        (Some("never-copy".into()), Some(never_copy)),
        "a normal hit keeps the never-copy record"
    );

    case.upstream_hits(&[(
        A_OUT,
        make_upstream_hit(second_never_copy_cache_id, "second-never-copy"),
    )])
    .await;
    assert_eq!(
        read_output_url_and_verifier_id().await,
        (Some("never-copy".into()), Some(never_copy)),
        "a hit from another never-copy upstream keeps the never-copy record"
    );
    case.finish().await;
}
