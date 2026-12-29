/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::build::BuildStatus::{Queued, Skipped};
use gradient_entity::evaluation::EvaluationStatus::{
    self, Aborted, Building, EvaluatingDerivation,
};
use gradient_entity::ids::EvaluationId;
use gradient_fixtures::shape::{Shape, shape};
use gradient_wire::types::BuildFailureKind;

use super::{
    A, A_OUT, B, B_OUT, C, C_OUT, Case, D, D_OUT, commit_of, drv, narinfo, with_attr, with_output,
};
use crate::messages::Transition;

fn older_evaluation_building_input(older: EvaluationId) -> Shape {
    shape()
        .evaluation(older)
        .evaluation_status(Building)
        .with_http_upstream()
        .derivation(D)
        .inputs_recorded()
        .entry_point("pkg.d")
        .job()
        .probed()
        .drv_cached()
        .output(D_OUT)
        .build_status(Queued)
}

fn newer_evaluation_substituting_root(
    older: EvaluationId,
    newer: EvaluationId,
    status: EvaluationStatus,
) -> Shape {
    older_evaluation_building_input(older)
        .evaluation(newer)
        .evaluation_status(status)
        .derivation(A)
        .inputs_recorded()
        .entry_point("pkg.a")
        .job()
        .probed()
        .drv_cached()
        .output(A_OUT)
        .cache_available()
        .depends_on(D)
        .build_status(Queued)
}

async fn assert_input_outlives_older_evaluation(
    case: &Case,
    older: EvaluationId,
    newer: EvaluationId,
) {
    assert!(case.job(newer, D).await.is_some(), "newer names the input");
    case.set_evaluation_status(older, Aborted).await;
    case.transition(Transition::AbortEvaluationSharedBuilds {
        evaluation: older,
        hard: true,
    })
    .await;
    assert_eq!(case.status(D).await, Queued);
    case.zero_drift("the abort of the older evaluation").await;
}

async fn fail_substitution_twice(status: EvaluationStatus) {
    let (older, newer) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(newer_evaluation_substituting_root(older, newer, status)).await;
    assert!(case.job(newer, D).await.is_none());

    for _ in 0..2 {
        case.assigned(newer, A, true).await.expect("claimed");
        case.build_started(A).await;
        case.build_failed(A, BuildFailureKind::SubstituteUnavailable, &[])
            .await;
        case.close_assignment(A).await;
    }

    assert_input_outlives_older_evaluation(&case, older, newer).await;
    case.finish().await;
}

#[tokio::test]
async fn exhausted_substitution_names_the_inputs_of_the_build() {
    fail_substitution_twice(Building).await;
}

#[tokio::test]
async fn exhausted_substitution_of_an_import_names_the_inputs_of_the_build() {
    fail_substitution_twice(EvaluatingDerivation).await;
}

#[tokio::test]
async fn upstream_hit_names_its_missing_runtime_dependency() {
    let (older, newer) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        older_evaluation_building_input(older)
            .derivation(B)
            .inputs_recorded()
            .entry_point("pkg.b")
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .cache_available()
            .depends_on(C)
            .build_status(Queued)
            .derivation(C)
            .inputs_recorded()
            .job()
            .drv_cached()
            .output(C_OUT)
            .depends_on(D)
            .build_status(Skipped)
            .evaluation(newer)
            .with_http_upstream(),
    )
    .await;
    let root = with_attr(with_output(drv(A, &[C]), A_OUT), "pkg.a");
    case.walk(case.tasked(newer, vec![root]).await).await;
    assert!(case.job(newer, D).await.is_none());

    case.upstream_hits(&[(A_OUT, narinfo(&[(A_OUT, "a"), (D_OUT, "d")]))])
        .await;

    assert_input_outlives_older_evaluation(&case, older, newer).await;
    case.finish().await;
}

#[tokio::test]
async fn uploaded_output_names_its_missing_runtime_dependency() {
    let (older, newer) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(newer_evaluation_substituting_root(older, newer, Building)).await;
    assert!(case.job(newer, D).await.is_none());

    case.commit_nar(commit_of(A_OUT, "a", &[(A_OUT, "a"), (D_OUT, "d")]))
        .await;

    assert_input_outlives_older_evaluation(&case, older, newer).await;
    case.finish().await;
}

#[tokio::test]
async fn own_cache_hit_at_the_probe_answer_names_its_missing_runtime_dependency() {
    let (older, newer) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(newer_evaluation_substituting_root(older, newer, Building)).await;
    case.commit_nar(commit_of(A_OUT, "a", &[(A_OUT, "a"), (D_OUT, "d")]))
        .await;
    case.sql(&format!(
        "UPDATE derivation_build SET probed = false, probed_at = NULL, status = 0, \
             queued_at = NULL, fetchable = false, cache_available = false \
         WHERE derivation = '{}'; \
         DELETE FROM build_job WHERE evaluation = '{newer}' AND derivation = '{}'",
        case.db.id_of(A).await,
        case.db.id_of(D).await,
    ))
    .await;
    assert!(case.job(newer, D).await.is_none());

    case.upstream_probed(&[A]).await;

    assert!(case.sb(A).await.cache_available);
    assert_input_outlives_older_evaluation(&case, older, newer).await;
    case.finish().await;
}
