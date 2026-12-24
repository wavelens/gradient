/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;

use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation_message;
use gradient_entity::ids::EvaluationId;
use gradient_entity::{EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH, RotatedHashMapping};
use gradient_fixtures::shape::shape;
use gradient_wire::types::{BuildOutput, BuildProduct, DerivationOutput};

use super::{A, A_OUT, B_OUT, Case, X, X_OUT, drv, nar, narinfo, store_path, with_attr};

fn content_addressed(path: &str) -> gradient_wire::types::DiscoveredDerivation {
    let mut derivation = with_attr(drv(path, &[]), "pkg.a");
    derivation.outputs.push(DerivationOutput {
        name: "out".into(),
        path: String::new(),
    });
    derivation
}

fn realised(hash: &str, package: &str) -> BuildOutput {
    BuildOutput {
        name: "out".into(),
        store_path: store_path(hash, package),
        hash: hash.into(),
        nar_size: None,
        nar_hash: None,
        products: Vec::new(),
    }
}

#[tokio::test]
async fn r01_a_build_records_the_realised_path_of_a_content_addressed_output() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    case.walk(case.tasked(e1, vec![content_addressed(A)]).await)
        .await;

    let unrealised = case.output_of(A, "out").await;
    assert_eq!(
        (
            unrealised.hash,
            unrealised.package,
            unrealised.path_known_after_build
        ),
        (None, None, true),
        "after 1: output(A,out)"
    );

    case.built_outputs(A, vec![realised(A_OUT, "a")], false)
        .await;

    let output = case.output_of(A, "out").await;
    assert_eq!(
        (output.hash.as_deref(), output.package.as_deref()),
        (Some(A_OUT), Some("a")),
        "after 2: output(A,out)"
    );
    case.finish().await;
}

#[tokio::test]
async fn r02_completed_build_after_upload_of_content_addressed_output_with_path_known_only_after_build()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    case.walk(case.tasked(e1, vec![content_addressed(A)]).await)
        .await;

    case.built_outputs(A, vec![realised(A_OUT, "a")], false)
        .await;
    case.commit_nar(nar(A_OUT, "a")).await;
    case.mark_building_and_complete(A).await;

    let a = case.sb(A).await;
    assert_eq!(
        (a.status, a.fetchable),
        (BuildStatus::Completed, true),
        "after 3: sb(A)"
    );
    case.finish().await;
}

#[tokio::test]
async fn r03_a_content_addressed_path_realised_after_a_reference_to_it_counts_as_missing_until_its_nar_is_stored()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .derivation(X)
            .inputs_recorded()
            .entry_point("pkg.x")
            .job()
            .output(X_OUT),
    )
    .await;
    case.walk(case.tasked(e1, vec![content_addressed(A)]).await)
        .await;
    case.upstream_hits(&[(X_OUT, narinfo(&[(X_OUT, "x"), (A_OUT, "a")]))])
        .await;

    let x = case.sb(X).await;
    assert_eq!(
        (x.cache_available, x.missing_runtime_deps),
        (true, 0),
        "after 1: sb(X) cache_available, missing_runtime_deps"
    );
    case.zero_drift("step 1").await;

    case.built_outputs(A, vec![realised(A_OUT, "a")], false)
        .await;

    let x = case.sb(X).await.missing_runtime_deps;
    assert_eq!(x, 1, "after 2: sb(X).missing_runtime_deps");
    case.zero_drift("step 2").await;

    case.commit_nar(nar(A_OUT, "a")).await;

    let x = case.sb(X).await.missing_runtime_deps;
    assert_eq!(x, 0, "after 3: sb(X).missing_runtime_deps");
    case.zero_drift("step 3").await;
    case.finish().await;
}

#[tokio::test]
async fn build_output_report_for_old_dispatched_job_after_requeue_is_ignored() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    case.walk(case.tasked(e1, vec![content_addressed(A)]).await)
        .await;

    let old_dispatch = case
        .insert_open_dispatched_job_for_shared_build_without_claim_gate(A)
        .await;
    case.close_assignment(A).await;
    let new_dispatch = case
        .insert_open_dispatched_job_for_shared_build_without_claim_gate(A)
        .await;

    case.send_build_output_for_build_path_naming_dispatched_job_id(
        A,
        old_dispatch,
        vec![realised(B_OUT, "a")],
        false,
    )
    .await;
    let output = case.output_of(A, "out").await;
    assert_eq!(
        (output.hash, output.package),
        (None, None),
        "after 1: the report of the old dispatch is ignored"
    );

    case.send_build_output_for_build_path_naming_dispatched_job_id(
        A,
        new_dispatch,
        vec![realised(A_OUT, "a")],
        false,
    )
    .await;
    let output = case.output_of(A, "out").await;
    assert_eq!(
        (output.hash.as_deref(), output.package.as_deref()),
        (Some(A_OUT), Some("a")),
        "after 2: the report of the open dispatch is recorded"
    );
    case.finish().await;
}

#[tokio::test]
async fn missing_hydra_build_product_warning_names_original_path_not_stored_path_with_rotated_mapping()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start_with_mapping(shape().evaluation(e1), Arc::new(RotatedHashMapping)).await;
    case.walk(case.tasked(e1, vec![content_addressed(A)]).await)
        .await;

    let product = BuildProduct {
        file_type: "file".into(),
        subtype: "doc".into(),
        name: "file".into(),
        path: format!("/nix/store/{EXAMPLE_STORED_HASH}-out/file"),
        size: None,
    };
    let output = BuildOutput {
        products: vec![product],
        ..realised(A_OUT, "a")
    };
    case.built_outputs(A, vec![output], false).await;

    let messages: Vec<String> = case
        .db
        .rows::<evaluation_message::Entity>()
        .await
        .into_iter()
        .filter(|m| m.evaluation == e1)
        .map(|m| m.message)
        .collect();
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(messages[0].contains(EXAMPLE_ORIGINAL_HASH), "{messages:?}");
    assert!(!messages[0].contains(EXAMPLE_STORED_HASH), "{messages:?}");
    case.finish().await;
}

#[tokio::test]
async fn many_missing_products_of_a_report_store_one_warning_with_their_count() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    case.walk(case.tasked(e1, vec![content_addressed(A)]).await)
        .await;

    let output = BuildOutput {
        products: (0..200)
            .map(|i| BuildProduct {
                file_type: "file".into(),
                subtype: "doc".into(),
                name: format!("file-{i}"),
                path: format!("/nix/store/{A_OUT}-a/file-{i}"),
                size: None,
            })
            .collect(),
        ..realised(A_OUT, "a")
    };
    case.built_outputs(A, vec![output], false).await;

    let messages: Vec<String> = case
        .db
        .rows::<evaluation_message::Entity>()
        .await
        .into_iter()
        .map(|m| m.message)
        .collect();
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(
        messages[0].starts_with("200 ") && messages[0].ends_with("file-4 and 195 more"),
        "{messages:?}"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_substituted_report_without_products_keeps_the_recorded_products() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    case.walk(case.tasked(e1, vec![content_addressed(A)]).await)
        .await;
    let built = BuildOutput {
        products: vec![BuildProduct {
            file_type: "file".into(),
            subtype: "doc".into(),
            name: "file".into(),
            path: format!("{}/file", store_path(A_OUT, "a")),
            size: Some(1),
        }],
        ..realised(A_OUT, "a")
    };
    case.built_outputs(A, vec![built], false).await;
    let products = "SELECT count(*) FROM build_product";
    assert_eq!(case.count(products).await, 1, "after 1: one product");

    case.built_outputs(A, vec![realised(A_OUT, "a")], true)
        .await;
    assert_eq!(case.count(products).await, 1, "after 2: product kept");

    case.built_outputs(A, vec![realised(A_OUT, "a")], false)
        .await;
    assert_eq!(case.count(products).await, 0, "after 3: product replaced");
    case.finish().await;
}
