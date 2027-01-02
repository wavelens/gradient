/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap};

use gradient_db::scheduling::build_input_closure::input_closure_rows_after_commit;
use gradient_db::scheduling::dependency_graph::DependencyGraph;
use gradient_db::scheduling::dependency_graph_load::load_evaluation_derivations;
use gradient_entity::build::BuildStatus::{self, Completed, Created, Queued, Skipped, Substituted};
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{DerivationId, EvaluationId};
use gradient_entity::{derivation_feature, derivation_input_source, derivation_output, feature};
use gradient_fixtures::database::TestDependencyLink;
use gradient_fixtures::shape::shape;
use gradient_wire::types::{DerivationOutput, DiscoveredDerivation};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

use super::writer::{Injection, inject_error};
use super::{
    A, A_OUT, A_OUT2, B, B_OUT, C, C_OUT, Case, D, F_OUT, F1, F2, X, X_OUT, Y, Y_OUT, Z, Z_OUT,
    as_set, batch, chain, chain_done, drv, drv_nar, store_path, with_attr, with_ifd, with_limits,
    with_output,
};
use crate::test_ctx::{Batch, BatchReport};
use crate::writer::{
    DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS, in_savepoint,
    run_transaction_with_savepoint_retry,
};

#[derive(Debug, Default, PartialEq)]
struct SharedBuild {
    status: BuildStatus,
    cache_available: bool,
    probed: bool,
    wanted: bool,
    blocking_deps: i32,
    missing_runtime_deps: i32,
    fetchable: bool,
    attempt: i32,
}

async fn shared_build(case: &Case, path: &str) -> SharedBuild {
    let row = case.sb(path).await;
    SharedBuild {
        status: row.status,
        cache_available: row.cache_available,
        probed: row.probed,
        wanted: row.wanted,
        blocking_deps: row.blocking_deps,
        missing_runtime_deps: row.missing_runtime_deps,
        fetchable: row.fetchable,
        attempt: row.attempt,
    }
}

async fn named(case: &Case, evaluation: EvaluationId, path: &str) -> bool {
    case.job(evaluation, path).await.is_some()
}

async fn read_unrecorded_input_closure_count(case: &Case, path: &str) -> i32 {
    case.derivation(path).await.unrecorded_input_closure_count
}

async fn walk(
    case: &Case,
    evaluation: EvaluationId,
    derivations: Vec<DiscoveredDerivation>,
) -> BatchReport {
    case.walk(case.tasked(evaluation, derivations).await).await
}

fn walked(path: &str, output: &str, dependencies: &[&str]) -> DiscoveredDerivation {
    with_output(drv(path, dependencies), output)
}

fn a_above_b() -> DiscoveredDerivation {
    with_attr(walked(A, A_OUT, &[B]), "pkg.a")
}

async fn a_above_a_walked_b(case: &Case, evaluation: EvaluationId) -> Batch {
    let derivations = vec![a_above_b(), walked(B, B_OUT, &[])];
    case.tasked(evaluation, derivations).await
}

#[tokio::test]
async fn b01_a_first_batch_writes_its_graph_rows_and_leaves_the_unwanted_stub_skipped() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1).with_http_upstream()).await;
    let gv = case.gv(e1).await;

    let report = walk(&case, e1, vec![a_above_b()]).await;

    let (a, b) = (case.derivation(A).await, case.derivation(B).await);
    assert_eq!(
        (a.inputs_recorded, a.unrecorded_input_closure_count),
        (true, 1),
        "after 1: A"
    );
    assert_eq!(
        (b.inputs_recorded, b.unrecorded_input_closure_count),
        (false, 0),
        "after 1: B"
    );
    let kind = case.dependency_link(A, B).await;
    assert_eq!(
        kind,
        Some(TestDependencyLink::Build),
        "after 1: edge(A,B).kind"
    );
    let output = case.output_of(A, "out").await;
    assert_eq!(
        output.hash.as_deref(),
        Some(A_OUT),
        "after 1: output(A,out).hash"
    );
    let stored = case.output_stored(A, "out").await;
    assert_eq!(
        (stored, output.external_url),
        (false, None),
        "after 1: output(A,out)"
    );
    let created = SharedBuild {
        wanted: true,
        blocking_deps: 1,
        ..Default::default()
    };

    assert_eq!(shared_build(&case, A).await, created, "after 1: sb(A)");
    for path in [A, B] {
        let aborted = case.job(e1, path).await.map(|job| job.aborted);
        assert_eq!(aborted, Some(false), "after 1: job of E1 on {path}");
    }

    let entry_point = case.entry_point(e1, "pkg.a").await;
    let derivation = entry_point.map(|row| row.derivation);
    assert_eq!(derivation, Some(a.id), "after 1: entry_point(E1, pkg.a)");
    let columns = (report.walked, report.skipped);
    assert_eq!(columns, (1, false), "after 1: report");
    let asked = case.ids(&[A]).await;
    assert_eq!(as_set(&report.to_probe), asked, "after 1: report.to_probe");
    assert!(case.gv(e1).await > gv, "after 1: gv(E1) rose");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [2, 1, 0, 0, 0], "after 1: counters(E1)");
    let skipped = SharedBuild {
        status: Skipped,
        ..Default::default()
    };

    assert_eq!(shared_build(&case, B).await, skipped, "after 1: sb(B)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn b02_a_batch_outside_the_evaluating_statuses_is_skipped_and_fetching_is_accepted() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Completed)
            .evaluation(e2)
            .evaluation_status(EvaluationStatus::Fetching),
    )
    .await;

    let entry_point = || vec![with_attr(walked(A, A_OUT, &[]), "pkg.a")];
    let gv = case.gv(e1).await;

    let report = walk(&case, e1, entry_point()).await;

    assert!(report.skipped, "after 1: report.skipped");
    let a = case.find_derivation(A).await;
    assert_eq!(a, None, "after 1: derivation(A)");
    let row = case.entry_point(e1, "pkg.a").await;
    assert_eq!(row, None, "after 1: entry_point(E1, pkg.a)");
    assert_eq!(case.gv(e1).await, gv, "after 1: gv(E1)");
    case.zero_drift("step 1").await;
    let gv = case.gv(e2).await;

    let report = walk(&case, e2, entry_point()).await;

    assert!(!report.skipped, "after 2: report.skipped");
    let a = case.derivation(A).await;
    assert!(a.inputs_recorded, "after 2: derivation(A).inputs_recorded");
    assert!(named(&case, e2, A).await, "after 2: build_job(E2,A)");
    assert!(case.gv(e2).await > gv, "after 2: gv(E2) rose");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn b03_walking_a_stub_marks_it_walked_and_drops_the_unwalked_inputs_of_its_parent() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .with_http_upstream()
            .derivation(A)
            .inputs_recorded()
            .with_verified_serialized_derivation_hash_for_dependent_output_paths()
            .entry_point("pkg.a")
            .job()
            .probed()
            .drv_cached()
            .output(A_OUT)
            .depends_on(B)
            .derivation(B)
            .job(),
    )
    .await;

    let gv = case.gv(e1).await;

    let report = walk(&case, e1, vec![walked(B, B_OUT, &[])]).await;

    let b = case.derivation(B).await;
    assert!(b.inputs_recorded, "after 1: derivation(B).inputs_recorded");
    let inputs = read_unrecorded_input_closure_count(&case, A).await;
    assert_eq!(
        inputs, 0,
        "after 1: derivation(A).unrecorded_input_closure_count"
    );
    assert_eq!(report.walked, 1, "after 1: report.walked");
    let asked = case.ids(&[B]).await;
    assert_eq!(as_set(&report.to_probe), asked, "after 1: report.to_probe");
    assert_eq!(case.probe_requests(), asked, "after 1: probe requests");
    let wanted = SharedBuild {
        wanted: true,
        ..Default::default()
    };

    assert_eq!(shared_build(&case, B).await, wanted, "after 1: sb(B)");
    let a = case.sb(A).await;
    let columns = (a.status, a.blocking_deps);
    assert_eq!(columns, (Created, 1), "after 1: sb(A)");
    let jobs = case.jobs(e1).await.len();
    assert_eq!(jobs, 2, "after 1: build jobs of E1");
    let known = case.known(&[A, B]).await;
    assert_eq!(known, [A, B], "after 1: known_derivations");
    assert!(case.gv(e1).await > gv, "after 1: gv(E1) rose");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [2, 2, 0, 0, 0], "after 1: counters(E1)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn b04_a_batch_delivered_twice_changes_only_graph_version() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1).with_http_upstream()).await;

    walk(&case, e1, vec![a_above_b()]).await;

    let (after_1, gv) = (case.rows().await, case.gv(e1).await);
    case.zero_drift("step 1").await;

    let report = walk(&case, e1, vec![a_above_b()]).await;

    let columns = (report.walked, report.skipped);
    assert_eq!(columns, (0, false), "after 2: report");
    assert_eq!(report.to_probe, vec![], "after 2: report.to_probe");
    let after_2 = case.rows().await;
    let tables = [
        "derivation",
        "derivation_dependency",
        "derivation_output",
        "build_job",
        "entry_point",
        "derivation_build",
    ];

    let rows = tables.map(|table| after_2[table].len());
    assert_eq!(rows, [2, 1, 1, 2, 1, 2], "after 2: rows of {tables:?}");
    assert_eq!(after_2, after_1, "after 2: every row as after 1");
    assert!(case.gv(e1).await > gv, "after 2: gv(E1) rose");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [2, 1, 0, 0, 0], "after 2: counters(E1)");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn b05_a_build_edge_onto_a_runtime_edge_becomes_both_and_the_counters_include_it() {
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
            .runtime_depends_on(B)
            .both_depends_on(C)
            .depends_on(D)
            .derivation(B)
            .job()
            .output(B_OUT)
            .derivation(C)
            .job()
            .output(C_OUT)
            .derivation(D)
            .job(),
    )
    .await;

    let gv = case.gv(e1).await;
    let a = with_attr(walked(A, A_OUT, &[B, C, D]), "pkg.a");

    let report = walk(&case, e1, vec![a]).await;

    let to_b = case.dependency_link(A, B).await;
    assert_eq!(
        to_b,
        Some(TestDependencyLink::Both),
        "after 1: edge(A,B).kind"
    );
    let to_c = case.dependency_link(A, C).await;
    assert_eq!(
        to_c,
        Some(TestDependencyLink::Both),
        "after 1: edge(A,C).kind"
    );
    let to_d = case.dependency_link(A, D).await;
    assert_eq!(
        to_d,
        Some(TestDependencyLink::Build),
        "after 1: edge(A,D).kind"
    );
    let inputs = read_unrecorded_input_closure_count(&case, A).await;
    assert_eq!(
        inputs, 3,
        "after 1: derivation(A).unrecorded_input_closure_count"
    );
    let a = case.sb(A).await;
    let columns = (a.blocking_deps, a.missing_runtime_deps, a.status);
    assert_eq!(columns, (3, 1, Created), "after 1: sb(A)");
    assert_eq!(report.walked, 0, "after 1: report.walked");
    assert!(case.gv(e1).await > gv, "after 1: gv(E1) rose");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [4, 4, 0, 0, 0], "after 1: counters(E1)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn b06_a_grown_edge_set_raises_graph_version_of_every_naming_evaluation_once() {
    let (e1, e2, e3) = (
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
        EvaluationId::now_v7(),
    );

    let case = Case::start(
        shape()
            .evaluation(e1)
            .with_http_upstream()
            .derivation(X)
            .inputs_recorded()
            .entry_point("pkg.x")
            .job()
            .probed()
            .drv_cached()
            .output(X_OUT)
            .depends_on(A)
            .derivation(A)
            .job()
            .evaluation(e2)
            .with_http_upstream()
            .derivation(Y)
            .inputs_recorded()
            .entry_point("pkg.y")
            .job()
            .probed()
            .drv_cached()
            .output(Y_OUT)
            .depends_on(A)
            .derivation(A)
            .job()
            .evaluation(e3)
            .with_http_upstream()
            .derivation(Z)
            .inputs_recorded()
            .entry_point("pkg.z")
            .job()
            .probed()
            .drv_cached()
            .output(Z_OUT)
            .build_status(Queued),
    )
    .await;

    let gv = [case.gv(e1).await, case.gv(e2).await, case.gv(e3).await];

    walk(&case, e1, vec![walked(A, A_OUT, &[B, C])]).await;

    let a = case.derivation(A).await;
    let columns = (a.inputs_recorded, a.unrecorded_input_closure_count);
    assert_eq!(columns, (true, 2), "after 1: derivation(A)");
    for stub in [B, C] {
        let kind = case.dependency_link(A, stub).await;
        assert_eq!(
            kind,
            Some(TestDependencyLink::Build),
            "after 1: edge(A, {stub})"
        );
        let derivation = case.derivation(stub).await;
        assert!(!derivation.inputs_recorded, "after 1: {stub} is a stub");
        assert!(named(&case, e1, stub).await, "after 1: E1 job on {stub}");
        assert!(!named(&case, e2, stub).await, "after 1: E2 job on {stub}");
    }

    let after = [case.gv(e1).await, case.gv(e2).await, case.gv(e3).await];
    let expected = [gv[0] + 1, gv[1] + 1, gv[2]];
    assert_eq!(after, expected, "after 1: gv of E1, E2, E3");
    let a = case.sb(A).await;
    let columns = (a.status, a.wanted, a.blocking_deps, a.probed);
    assert_eq!(columns, (Created, true, 2, false), "after 1: sb(A)");
    for parent in [X, Y] {
        let inputs = read_unrecorded_input_closure_count(&case, parent).await;
        assert_eq!(
            inputs, 1,
            "after 1: unrecorded_input_closure_count of {parent}"
        );
    }

    let counters = [case.counters(e1).await, case.counters(e2).await];
    let expected = [[4, 2, 0, 0, 0], [2, 2, 0, 0, 0]];
    assert_eq!(counters, expected, "after 1: counters of E1, E2");
    for stub in [B, C] {
        let row = case.sb(stub).await;
        let columns = (row.status, row.wanted);
        assert_eq!(columns, (Skipped, false), "after 1: sb({stub})");
    }

    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn b_failed_first_derivation_drops_rest() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let a = walked(A, A_OUT, &["/nix/store/not-a-store-path"]);
    let failing = case
        .tasked(e1, vec![with_attr(a, "pkg.a"), walked(C, C_OUT, &[])])
        .await;
    crate::writer::RECORD_ROW_BUDGET_OVERRIDE.set(Some(1));

    let result = case.walk_result(failing).await;

    crate::writer::RECORD_ROW_BUDGET_OVERRIDE.set(None);
    assert!(result.is_err(), "result: {result:?}");
    let c = case.find_derivation(C).await;
    assert_eq!(c, None, "derivation(C)");
    let status = case.evaluation(e1).await.status;
    assert_eq!(status, EvaluationStatus::Failed, "status of E1");
    case.zero_drift("after the failed split batch").await;
    case.finish().await;
}

#[tokio::test]
async fn b07_a_dependency_that_is_no_store_path_fails_the_whole_batch() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let gv = case.gv(e1).await;
    let c = || walked(C, C_OUT, &[]);
    let a = walked(A, A_OUT, &["/nix/store/not-a-store-path"]);
    let failing = case.tasked(e1, vec![with_attr(a, "pkg.a"), c()]).await;

    let result = case.walk_result(failing).await;

    assert!(result.is_err(), "after 1: result: {result:?}");
    let a = case.find_derivation(A).await;
    assert_eq!(a, None, "after 1: derivation(A)");
    let derivation = case.find_derivation(C).await;
    assert_eq!(derivation, None, "after 1: derivation(C)");
    let entry_point = case.entry_point(e1, "pkg.a").await;
    assert_eq!(entry_point, None, "after 1: entry_point(E1, pkg.a)");
    assert_eq!(case.gv(e1).await, gv, "after 1: gv(E1)");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [0; 5], "after 1: counters(E1)");
    let status = case.evaluation(e1).await.status;
    assert_eq!(status, EvaluationStatus::Failed, "after 1: status of E1");
    case.zero_drift("step 1").await;

    let report = walk(&case, e1, vec![c()]).await;

    assert!(report.skipped, "after 2: report.skipped");
    let derivation = case.find_derivation(C).await;
    assert_eq!(derivation, None, "after 2: derivation(C)");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn b08_walked_derivation_build_limits_are_written_onto_its_derivation_row_only_dependency_keeps_no_limits_and_shared_build_keeps_other_columns()
 {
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
            .derivation(C)
            .job()
            .build_status(Skipped),
    )
    .await;

    case.override_sb(B, |row| row.prioritized = true).await;
    let b = with_limits(walked(B, B_OUT, &[C]), 3600, 600);

    walk(&case, e1, vec![b]).await;

    let b = case.derivation(B).await;
    let limits = (b.timeout_secs, b.max_silent_secs);
    assert_eq!(limits, (Some(3600), Some(600)), "after 1: derivation(B)");
    let c = case.derivation(C).await;
    let limits = (c.timeout_secs, c.max_silent_secs);
    assert_eq!(limits, (None, None), "after 1: derivation(C)");
    let b = case.sb(B).await;
    let columns = (b.status, b.probed, b.wanted, b.prioritized);
    assert_eq!(columns, (Created, false, true, true), "after 1: sb(B)");
    let c = case.sb(C).await;
    let columns = (c.status, c.wanted);
    assert_eq!(columns, (Skipped, false), "after 1: sb(C)");
    let inputs = read_unrecorded_input_closure_count(&case, A).await;
    assert_eq!(
        inputs, 1,
        "after 1: derivation(A).unrecorded_input_closure_count"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn b09_a_derivation_with_a_stored_output_starts_substituted_and_fetchable() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .with_http_upstream()
            .cached_path(B_OUT, "b")
            .references(&[(B_OUT, "b")]),
    )
    .await;

    let batch = a_above_a_walked_b(&case, e1).await;

    let report = case.walk(batch).await;

    let substituted = SharedBuild {
        status: Substituted,
        fetchable: true,
        ..Default::default()
    };

    assert_eq!(shared_build(&case, B).await, substituted, "after 1: sb(B)");
    let a = case.sb(A).await;
    let columns = (a.status, a.wanted, a.blocking_deps, a.probed);
    assert_eq!(columns, (Created, true, 0, false), "after 1: sb(A)");
    let inputs = read_unrecorded_input_closure_count(&case, A).await;
    assert_eq!(
        inputs, 0,
        "after 1: derivation(A).unrecorded_input_closure_count"
    );
    let counters = case.counters(e1).await;
    assert_eq!(counters, [2, 1, 0, 0, 0], "after 1: counters(E1)");
    let stored = case.output_stored(B, "out").await;
    assert!(stored, "after 1: cached_path(output(B,out).hash) stored");
    let asked = case.ids(&[A, B]).await;
    assert_eq!(as_set(&report.to_probe), asked, "after 1: report.to_probe");
    case.zero_drift("step 1").await;

    case.upstream_probed(&[A]).await;

    let a = case.sb(A).await;
    assert_eq!((a.probed, a.status), (true, Created), "after 2: sb(A)");
    case.zero_drift("step 2").await;

    case.commit_nar(drv_nar(A)).await;

    let status = case.sb(A).await.status;
    assert_eq!(status, Queued, "after 3: sb(A).status");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [2, 1, 0, 1, 0], "after 3: counters(E1)");
    case.zero_drift("step 3").await;
    case.finish().await;
}

#[tokio::test]
async fn b10_a_derivation_without_a_stored_output_is_not_substituted() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1).with_http_upstream()).await;
    let batch = a_above_a_walked_b(&case, e1).await;

    case.walk(batch).await;

    let skipped = SharedBuild {
        status: Skipped,
        ..Default::default()
    };

    assert_eq!(shared_build(&case, B).await, skipped, "after 1: sb(B)");
    let stored = case.output_stored(B, "out").await;
    assert!(!stored, "after 1: cached_path(output(B,out).hash) stored");
    let blocking_deps = case.sb(A).await.blocking_deps;
    assert_eq!(blocking_deps, 1, "after 1: sb(A).blocking_deps");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [2, 1, 0, 0, 0], "after 1: counters(E1)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn b11_an_existing_shared_build_with_a_stored_output_keeps_its_status() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(chain_done(e1).evaluation(e2)).await;
    let attempt = case.sb(B).await.attempt;
    let b = case.tasked(e2, vec![walked(B, B_OUT, &[])]).await;

    case.walk(b).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.status, b.attempt),
        (Completed, attempt),
        "after 1: sb(B)"
    );
    assert!(named(&case, e2, B).await, "after 1: build_job(E2,B)");
    let counters = case.counters(e2).await;
    assert_eq!(counters, [1, 0, 0, 0, 0], "after 1: counters(E2)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn b12_an_entry_point_is_not_duplicated_and_a_batch_without_a_task_creates_none() {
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
            .build_status(Queued),
    )
    .await;

    let a = with_attr(walked(A, A_OUT, &[]), "pkg.a");
    let c = with_attr(walked(C, C_OUT, &[]), "pkg.c");

    walk(&case, e1, vec![a]).await;

    let entry_points = case.entry_points(e1).await.len();
    assert_eq!(entry_points, 1, "after 1: entry points of E1");
    let status = case.sb(A).await.status;
    assert_eq!(status, Queued, "after 1: sb(A).status");
    case.zero_drift("step 1").await;

    case.walk(Batch {
        derivations: vec![
            crate::messages::EvaluationBatchDerivation::test_batch_entry_from_discovered_derivation(
                c,
            ),
        ],
        ..batch(e1)
    })
    .await;

    let entry_point = case.entry_point(e1, "pkg.c").await;
    assert_eq!(entry_point, None, "after 2: entry_point(E1, pkg.c)");
    let derivation = case.derivation(C).await;
    assert!(
        derivation.inputs_recorded,
        "after 2: derivation(C).inputs_recorded"
    );
    assert!(named(&case, e1, C).await, "after 2: build_job(E1,C)");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [2, 1, 0, 1, 0], "after 2: counters(E1)");
    let c = case.sb(C).await;
    assert_eq!((c.status, c.wanted), (Skipped, false), "after 2: sb(C)");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn b12c_a_batch_saved_twice_leaves_the_rows_and_counters_of_the_first_save() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let saved_rows = async || {
        let mut rows = Vec::new();
        for table in [
            "derivation",
            "derivation_output",
            "derivation_dependency",
            "derivation_build",
            "entry_point",
            "build_job",
            "evaluation_message",
        ] {
            let sql = format!("SELECT count(*)::text FROM {table}");
            rows.extend(case.db.texts(&sql).await);
        }
        (rows, case.counters(e1).await)
    };
    let save = async || {
        case.walk(Batch {
            warnings: vec!["a warning".into()],
            errors: vec!["an error".into()],
            ..case
                .tasked(
                    e1,
                    vec![with_attr(walked(B, B_OUT, &[]), "pkg.b"), a_above_b()],
                )
                .await
        })
        .await;
    };

    save().await;
    let once = saved_rows().await;
    assert_eq!(case.entry_points(e1).await.len(), 2);
    save().await;
    assert_eq!(saved_rows().await, once);
    case.zero_drift("saved twice").await;
    case.finish().await;
}

#[tokio::test]
async fn b12b_imports_with_one_name_get_the_same_entry_points_in_any_order() {
    let [first, second, third] = [A, B, C].map(|path| format!("{}-source.drv", &path[..32]));
    let import = |path: &str| with_ifd(walked(path, &path[..32].replace('e', "0"), &[]));
    let name = "other.x86_64-linux.source";
    for batches in [
        vec![vec![&first], vec![&second], vec![&third], vec![&second]],
        vec![vec![&third], vec![&second], vec![&first], vec![&third]],
        vec![vec![&second], vec![&third, &first]],
        vec![vec![&third, &second, &first]],
    ] {
        let e1 = EvaluationId::now_v7();
        let case = Case::start(shape().evaluation(e1)).await;
        for batch in &batches {
            let imports = batch.iter().map(|path| import(path)).collect();
            walk(&case, e1, imports).await;
        }

        let mut named: Vec<_> = case
            .entry_points(e1)
            .await
            .into_iter()
            .map(|row| (row.eval, row.derivation))
            .collect();
        named.sort_unstable();
        let mut expected = vec![(name.to_owned(), case.derivation(&first).await.id)];
        for path in [&second, &third] {
            let id = case.derivation(path).await.id;
            expected.push((format!("{name}-{}", &path[..8]), id));
        }
        assert_eq!(named, expected, "{batches:?}");
        case.zero_drift("step 1").await;
        case.finish().await;
    }
}

#[tokio::test]
async fn b13_ifd_marks_the_derivation_and_a_plain_derivation_stays_unmarked() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let a = with_ifd(with_attr(walked(A, A_OUT, &[]), "pkg.a"));
    let b = with_attr(walked(B, B_OUT, &[]), "pkg.b");

    walk(&case, e1, vec![a, b]).await;

    let (a, b) = (case.derivation(A).await, case.derivation(B).await);
    assert_eq!((a.ifd, b.ifd), (true, false), "after 1: ifd of A, B");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn b14_walking_a_referenced_derivation_gives_its_referrer_a_runtime_edge() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .with_http_upstream()
            .derivation(X)
            .inputs_recorded()
            .entry_point("pkg.x")
            .job()
            .probed()
            .drv_cached()
            .output(X_OUT)
            .depends_on(A)
            .build_status(Queued)
            .derivation(A)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(A_OUT)
            .build_status(Completed)
            .cached_output(A)
            .references(&[(A_OUT, "a"), (B_OUT, "b")]),
    )
    .await;

    let gv = case.gv(e1).await;

    let report = walk(&case, e1, vec![walked(B, B_OUT, &[])]).await;

    let kind = case.dependency_link(A, B).await;
    assert_eq!(
        kind,
        Some(TestDependencyLink::Runtime),
        "after 1: edge(A,B).kind"
    );
    let a = case.sb(A).await;
    let columns = (a.status, a.missing_runtime_deps, a.fetchable, a.wanted);
    assert_eq!(columns, (Completed, 1, false, true), "after 1: sb(A)");
    let x = case.sb(X).await;
    let columns = (x.status, x.blocking_deps, x.wanted);
    assert_eq!(columns, (Created, 1, true), "after 1: sb(X)");
    let b = case.sb(B).await;
    let columns = (b.status, b.wanted, b.probed, b.blocking_deps);
    assert_eq!(columns, (Created, true, false, 0), "after 1: sb(B)");
    assert!(named(&case, e1, B).await, "after 1: build_job(E1,B)");
    let asked = case.ids(&[B]).await;
    assert_eq!(as_set(&report.to_probe), asked, "after 1: report.to_probe");
    assert!(case.gv(e1).await > gv, "after 1: gv(E1) rose");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [3, 3, 0, 0, 0], "after 1: counters(E1)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn b15_a_batch_writes_no_cache_available_on_a_second_producer_of_a_known_output() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .with_http_upstream()
            .derivation(F1)
            .inputs_recorded()
            .entry_point("pkg.f1")
            .job()
            .probed()
            .output(F_OUT)
            .cache_available()
            .build_status(Queued),
    )
    .await;

    let f2 = with_attr(walked(F2, F_OUT, &[]), "pkg.f2");

    let report = walk(&case, e1, vec![f2]).await;

    let f2 = case.sb(F2).await;
    let columns = (f2.status, f2.cache_available, f2.probed, f2.wanted);
    assert_eq!(columns, (Created, false, false, true), "after 1: sb(F2)");
    let output = case.output_of(F2, "out").await;
    assert_eq!(output.external_url, None, "after 1: output(F2,out)");
    let f1 = case.sb(F1).await;
    let columns = (f1.status, f1.cache_available);
    assert_eq!(columns, (Queued, true), "after 1: sb(F1)");
    let asked = case.ids(&[F2]).await;
    assert_eq!(as_set(&report.to_probe), asked, "after 1: report.to_probe");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [2, 2, 0, 1, 0], "after 1: counters(E1)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn b16_an_empty_batch_changes_nothing() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1)).await;
    let (rows, gv) = (case.rows().await, case.gv(e1).await);

    let report = walk(&case, e1, Vec::new()).await;

    assert_eq!(report.walked, 0, "after 1: report.walked");
    assert_eq!(report.to_probe, vec![], "after 1: report.to_probe");
    assert_eq!(case.rows().await, rows, "after 1: all rows of CHAIN");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [2, 2, 0, 1, 0], "after 1: counters(E1)");
    assert_eq!(case.gv(e1).await, gv, "after 1: gv(E1) unchanged");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn b17_derivations_walked_in_the_same_batch_are_not_stubbed_and_all_go_to_the_probe() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1).with_http_upstream()).await;
    let b = walked(B, B_OUT, &[C]);
    let c = walked(C, C_OUT, &[]);

    let report = walk(&case, e1, vec![a_above_b(), b, c]).await;

    for path in [A, B, C] {
        let row = case.derivation(path).await;
        let columns = (row.inputs_recorded, row.unrecorded_input_closure_count);
        assert_eq!(columns, (true, 0), "after 1: derivation({path})");
    }

    assert_eq!(report.walked, 3, "after 1: report.walked");
    let asked = case.ids(&[A, B, C]).await;
    assert_eq!(as_set(&report.to_probe), asked, "after 1: report.to_probe");
    let known = case.known(&[A, B, C]).await;
    assert_eq!(known, [A, B, C], "after 1: known_derivations");
    let a = case.sb(A).await;
    assert_eq!((a.status, a.wanted), (Created, true), "after 1: sb(A)");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [3, 1, 0, 0, 0], "after 1: counters(E1)");
    for path in [B, C] {
        let status = case.sb(path).await.status;
        assert_eq!(status, Skipped, "after 1: sb({path}).status");
    }

    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn b18_a_second_evaluation_walking_a_stored_subtree_names_all_of_it_and_walks_nothing() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(chain(e1).evaluation(e2)).await;
    for path in [A, B] {
        case.override_sb(path, |build| {
            build.probed_at = Some(chrono::Utc::now().naive_utc())
        })
        .await;
    }
    let gv = (case.gv(e1).await, case.gv(e2).await);

    let report = walk(&case, e2, vec![a_above_b()]).await;

    assert_eq!(report.walked, 0, "after 1: report.walked");
    let jobs = [named(&case, e2, A).await, named(&case, e2, B).await];
    assert_eq!(jobs, [true, true], "after 1: jobs of E2 on A, B");
    let entry_point = case.entry_point(e2, "pkg.a").await;
    assert!(entry_point.is_some(), "after 1: entry_point(E2, pkg.a)");
    let after = (case.gv(e1).await, case.gv(e2).await);
    assert_eq!(after, (gv.0, gv.1 + 1), "after 1: gv of E1, E2");
    let statuses = (case.sb(B).await.status, case.sb(A).await.status);
    assert_eq!(statuses, (Queued, Created), "after 1: sb(B), sb(A)");
    let counters = [case.counters(e2).await, case.counters(e1).await];
    let expected = [[2, 2, 0, 1, 0]; 2];
    assert_eq!(counters, expected, "after 1: counters of E2, E1");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn b19_a_kind_upgrade_to_both_is_a_grown_edge_set_for_the_other_naming_evaluation() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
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
            .runtime_depends_on(B)
            .build_status(Queued)
            .derivation(B)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .build_status(Queued)
            .evaluation(e2)
            .derivation(A)
            .job()
            .derivation(B)
            .job(),
    )
    .await;

    let gv = (case.gv(e1).await, case.gv(e2).await);

    walk(&case, e2, vec![a_above_b()]).await;

    let kind = case.dependency_link(A, B).await;
    assert_eq!(
        kind,
        Some(TestDependencyLink::Both),
        "after 1: edge(A,B).kind"
    );
    let inputs = read_unrecorded_input_closure_count(&case, A).await;
    assert_eq!(
        inputs, 0,
        "after 1: derivation(A).unrecorded_input_closure_count"
    );
    let after = (case.gv(e1).await, case.gv(e2).await);
    assert_eq!(after, (gv.0 + 1, gv.1 + 1), "after 1: gv of E1, E2");
    let a = case.sb(A).await;
    let columns = (a.blocking_deps, a.missing_runtime_deps, a.status);
    assert_eq!(columns, (1, 1, Created), "after 1: sb(A)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn b20_a_batch_with_errors_stores_the_message_and_the_verdict_is_failed() {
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
            .build_status(Completed)
            .cached_output(A),
    )
    .await;

    let message = "attribute pkg.b failed to evaluate";

    case.walk(Batch {
        errors: vec![message.to_owned()],
        ..case.tasked(e1, Vec::new()).await
    })
    .await;

    let errors = case.errors(e1).await;
    assert_eq!(errors, [message], "after 1: error messages of E1");
    let status = case.evaluation(e1).await.status;
    let evaluating = EvaluationStatus::EvaluatingDerivation;
    assert_eq!(status, evaluating, "after 1: evaluation(E1).status");
    case.zero_drift("step 1").await;
    case.stream_completed(e1).await;

    let status = case.evaluation(e1).await.status;
    assert_eq!(status, EvaluationStatus::Failed, "after 2: status of E1");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn b21_each_edge_records_the_outputs_its_derivation_builds_with() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let mut a = with_attr(walked(A, A_OUT, &[B, C]), "pkg.a");
    a.dependency_outputs = vec![vec!["out".to_owned(), "dev".to_owned()]];

    walk(&case, e1, vec![a]).await;

    let to_b = case.edge(A, B).await.map(|edge| edge.dependency_outputs);
    let named = Some(Some(vec!["out".to_owned(), "dev".to_owned()]));
    assert_eq!(to_b, named, "after 1: edge(A,B).dependency_outputs");
    let to_c = case.edge(A, C).await.map(|edge| edge.dependency_outputs);
    assert_eq!(
        to_c,
        Some(None),
        "after 1: edge(A,C).dependency_outputs, a dependency named without outputs"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

async fn read_required_system_features_by_derivation_path(
    case: &Case,
    paths: &[&str],
) -> BTreeSet<(String, String)> {
    let mut path_of = HashMap::new();
    for path in paths {
        path_of.insert(case.db.id_of(path).await, (*path).to_owned());
    }
    let names: HashMap<_, _> = case
        .db
        .rows::<feature::Entity>()
        .await
        .into_iter()
        .map(|row| (row.id, row.name))
        .collect();

    case.db
        .rows::<derivation_feature::Entity>()
        .await
        .into_iter()
        .filter_map(|link| {
            let path = path_of.get(&link.derivation)?.clone();
            Some((path, names[&link.feature].clone()))
        })
        .collect()
}

#[tokio::test]
async fn b22_a_batch_with_shared_and_two_feature_requirements_writes_expected_rows_reuses_existing_feature_and_rewrite_adds_nothing()
 {
    let e1 = EvaluationId::now_v7();
    let seed = shape()
        .evaluation(e1)
        .derivation(X)
        .inputs_recorded()
        .feature("kvm")
        .build_status(Skipped);
    let case = Case::start(seed).await;
    let seeded = case.db.rows::<feature::Entity>().await;
    let mut a = walked(A, A_OUT, &[]);
    a.required_features = vec!["kvm".to_owned(), "big-parallel".to_owned()];
    let mut b = walked(B, B_OUT, &[]);
    b.required_features = vec!["kvm".to_owned()];

    walk(&case, e1, vec![a.clone(), b.clone()]).await;

    let links = read_required_system_features_by_derivation_path(&case, &[X, A, B]).await;
    let expected = BTreeSet::from([
        (X.to_owned(), "kvm".to_owned()),
        (A.to_owned(), "kvm".to_owned()),
        (A.to_owned(), "big-parallel".to_owned()),
        (B.to_owned(), "kvm".to_owned()),
    ]);
    assert_eq!(links, expected, "(derivation, feature) link after step 1");
    let features: BTreeSet<_> = case
        .db
        .rows::<feature::Entity>()
        .await
        .into_iter()
        .map(|row| (row.name, row.id == seeded[0].id))
        .collect();
    let reused = BTreeSet::from([("big-parallel".to_owned(), false), ("kvm".to_owned(), true)]);
    assert_eq!(features, reused, "Feature name after 1: seeded kvm reused");
    let (feature_rows, link_rows) = (
        case.db.rows::<feature::Entity>().await,
        case.db.rows::<derivation_feature::Entity>().await,
    );

    walk(&case, e1, vec![a, b]).await;

    assert_eq!(
        case.db.rows::<feature::Entity>().await,
        feature_rows,
        "after 2: feature rows stay unchanged on a second run of the same batch"
    );
    assert_eq!(
        case.db.rows::<derivation_feature::Entity>().await,
        link_rows,
        "After 2: second write of same batch -> no new links"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn b23_recorded_evaluation_batch_writes_timeout_and_max_silent_limits_to_derivation_row_and_second_batch_leaves_it_unchanged()
 {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(shape().evaluation(e1).evaluation(e2)).await;

    walk(
        &case,
        e1,
        vec![with_limits(walked(B, B_OUT, &[]), 3600, 600)],
    )
    .await;

    let b = case.derivation(B).await;
    let limits = (b.timeout_secs, b.max_silent_secs);
    assert_eq!(limits, (Some(3600), Some(600)), "after 1: derivation(B)");

    walk(&case, e2, vec![with_limits(walked(B, B_OUT, &[]), 7, 3)]).await;

    let b = case.derivation(B).await;
    let limits = (b.timeout_secs, b.max_silent_secs);
    assert_eq!(limits, (Some(3600), Some(600)), "after 2: derivation(B)");
    case.zero_drift("step 2").await;
    case.finish().await;
}

async fn read_comparable_graph_summary_for_derivation_paths(
    case: &Case,
    evaluation: EvaluationId,
    paths: &[&str],
) -> (
    Vec<(SharedBuild, bool, i32)>,
    Vec<Option<TestDependencyLink>>,
    BTreeSet<String>,
    [i64; 5],
) {
    let mut builds = Vec::new();
    for path in paths {
        builds.push((
            shared_build(case, path).await,
            named(case, evaluation, path).await,
            read_unrecorded_input_closure_count(case, path).await,
        ));
    }
    let mut edges = Vec::new();
    for pair in paths.windows(2) {
        edges.push(case.dependency_link(pair[0], pair[1]).await);
    }
    let entry_points = case
        .entry_points(evaluation)
        .await
        .into_iter()
        .map(|entry_point| entry_point.eval)
        .collect();

    (builds, edges, entry_points, case.counters(evaluation).await)
}

#[tokio::test]
async fn b24_recording_three_derivations_in_one_combined_batch_leaves_the_same_shared_build_states_jobs_edges_entry_points_and_evaluation_counters_as_two_separate_batches()
 {
    let dependencies_first = || vec![walked(C, C_OUT, &[]), walked(B, B_OUT, &[C])];
    let (separate_evaluation, combined_evaluation) =
        (EvaluationId::now_v7(), EvaluationId::now_v7());
    let separate = Case::start(shape().evaluation(separate_evaluation)).await;
    let combined = Case::start(shape().evaluation(combined_evaluation)).await;

    walk(&separate, separate_evaluation, dependencies_first()).await;
    walk(&separate, separate_evaluation, vec![a_above_b()]).await;
    let mut all = dependencies_first();
    all.push(a_above_b());
    walk(&combined, combined_evaluation, all).await;

    assert_eq!(
        read_comparable_graph_summary_for_derivation_paths(
            &combined,
            combined_evaluation,
            &[A, B, C]
        )
        .await,
        read_comparable_graph_summary_for_derivation_paths(
            &separate,
            separate_evaluation,
            &[A, B, C]
        )
        .await,
    );
    separate.zero_drift("separate").await;
    combined.zero_drift("combined").await;
    separate.finish().await;
    combined.finish().await;
}

#[tokio::test]
async fn b25_a_batch_writes_the_first_of_two_outputs_with_one_name_a_floating_output_without_path_its_input_source_and_an_unscored_job()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let mut a = with_output(with_attr(drv(A, &[]), "pkg.a"), A_OUT);
    a.outputs.push(DerivationOutput {
        name: "out".into(),
        path: store_path(A_OUT2, "a"),
    });
    a.outputs.push(DerivationOutput {
        name: "dev".into(),
        path: String::new(),
    });
    a.input_sources = vec![store_path(C_OUT, "src"), store_path(C_OUT, "src")];

    walk(&case, e1, vec![a]).await;

    let out = case.output_of(A, "out").await;
    let expected = derivation_output::Model {
        id: out.id,
        derivation: out.derivation,
        name: "out".into(),
        hash: Some(A_OUT.into()),
        package: Some("a".into()),
        created_at: out.created_at,
        ..Default::default()
    };
    assert_eq!(out, expected, "after 1: output(A,out)");
    let dev = case.output_of(A, "dev").await;
    let expected = derivation_output::Model {
        id: dev.id,
        derivation: dev.derivation,
        name: "dev".into(),
        path_known_after_build: true,
        created_at: dev.created_at,
        ..Default::default()
    };
    assert_eq!(dev, expected, "after 1: output(A,dev)");
    let sources: Vec<(String, String)> = derivation_input_source::Entity::find()
        .filter(derivation_input_source::Column::Derivation.eq(case.db.id_of(A).await))
        .all(&case.db.connection())
        .await
        .expect("read the input sources of A")
        .into_iter()
        .map(|row| (row.hash, row.store_path.base()))
        .collect();
    let expected = vec![(C_OUT.to_owned(), format!("{C_OUT}-src"))];
    assert_eq!(sources, expected, "after 1: input sources of A");
    let job = case.job(e1, A).await.expect("E1 has a job on A");
    let columns = (job.score, job.score_breakdown, job.aborted);
    let expected = (0.0, serde_json::json!({}), false);
    assert_eq!(columns, expected, "after 1: job of E1 on A");
    case.zero_drift("step 1").await;
    case.finish().await;
}

fn numbered_derivations(numbers: std::ops::Range<usize>) -> Vec<DiscoveredDerivation> {
    let path = |i: usize| format!("{i:032}-n{i}.drv");
    numbers
        .map(|i| {
            let dependencies: BTreeSet<String> = [i.saturating_sub(1), i / 2]
                .into_iter()
                .filter(|&dependency| dependency != i)
                .map(path)
                .collect();
            let dependencies: Vec<&str> = dependencies.iter().map(String::as_str).collect();
            walked(&path(i), &format!("v{i:031}"), &dependencies)
        })
        .collect()
}

#[tokio::test]
async fn the_first_evaluation_on_an_empty_database_is_analysed_before_its_second_record() {
    use gradient_db::planner_statistics::{analyze_outdated_tables, tables_needing_analyze};
    use sea_orm::ConnectionTrait;

    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let connection = case.db.connection();
    walk(&case, e1, numbered_derivations(0..2000)).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !tables_needing_analyze(&connection)
        .await
        .unwrap()
        .iter()
        .any(|table| table == "derivation_dependency")
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the edge inserts never reached pg_stat_user_tables"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    let analysed = analyze_outdated_tables(&connection).await.unwrap();
    assert!(
        analysed
            .iter()
            .any(|table| table == "derivation_dependency")
    );

    walk(&case, e1, numbered_derivations(2000..4000)).await;

    let second: Vec<uuid::Uuid> = case
        .db
        .texts(&format!(
            "SELECT id::text FROM derivation WHERE hash >= '{:032}'",
            2000
        ))
        .await
        .iter()
        .map(|id| id.parse().unwrap())
        .collect();
    assert_eq!(second.len(), 2000);
    let fresh = vec![true; second.len()];
    let seed = gradient_db::sql::registry()
        .find(|query| query.name == "SEED_UNRECORDED_INPUT_CLOSURE_COUNTS")
        .expect("the registry holds the walk completeness seed");
    let plan: Vec<String> = connection
        .query_all_raw(seed.bind_built(
            format!("EXPLAIN {}", seed.text()),
            [second.into(), fresh.into()],
        ))
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get("", "QUERY PLAN").unwrap())
        .collect();
    let plan = plan.join("\n");
    assert!(
        !plan.contains("Seq Scan on derivation_dependency"),
        "{plan}"
    );
    case.finish().await;
}

const RECORDED_ROWS_BY_DERIVATION_HASH_SQL: [&str; 4] = [
    "SELECT concat_ws(' ', hash, name, inputs_recorded, unrecorded_input_closure_count, closure_size) FROM derivation ORDER BY 1",
    "SELECT concat_ws(' ', d.hash, p.hash, e.dependency_outputs::text) FROM derivation_dependency e \
     JOIN derivation d ON d.id = e.derivation JOIN derivation p ON p.id = e.dependency ORDER BY 1",
    "SELECT concat_ws(' ', d.hash, b.status, b.wanted, b.blocking_deps) FROM derivation_build b \
     JOIN derivation d ON d.id = b.derivation ORDER BY 1",
    "SELECT concat_ws(' ', d.hash, j.aborted, j.status_at_evaluation_end) FROM build_job j \
     JOIN derivation d ON d.id = j.derivation ORDER BY 1",
];

async fn record_one_thousand_derivations_in_groups_of(budget: usize) -> (Vec<Vec<String>>, usize) {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let mut parents_first: Vec<DiscoveredDerivation> =
        numbered_derivations(0..1000).into_iter().rev().collect();
    parents_first[0] = with_attr(parents_first[0].clone(), "pkg.root");
    let batch = case.tasked(e1, parents_first).await;
    crate::writer::RECORD_ROW_BUDGET_OVERRIDE.set(Some(budget));
    let kinds = case.record_writer_order(case.walk(batch)).await;
    crate::writer::RECORD_ROW_BUDGET_OVERRIDE.set(None);

    let mut rows = Vec::new();
    for sql in RECORDED_ROWS_BY_DERIVATION_HASH_SQL {
        rows.push(case.db.texts(sql).await);
    }
    case.zero_drift("after the record").await;
    case.finish().await;
    let records = kinds.iter().filter(|kind| **kind == "record").count();
    (rows, records)
}

#[tokio::test]
async fn b_an_evaluation_recorded_in_groups_of_one_hundred_equals_one_group() {
    let (in_groups, groups) = record_one_thousand_derivations_in_groups_of(100).await;
    let (at_once, single) = record_one_thousand_derivations_in_groups_of(5000).await;

    assert_eq!((groups, single), (10, 1), "record transactions");
    assert!(in_groups.iter().all(|table| !table.is_empty()));
    assert_eq!(in_groups, at_once);
}

fn closure_ids(case: &Case, root: DerivationId) -> Option<BTreeSet<DerivationId>> {
    Some(
        case.ctx
            .memory
            .derivation_dependencies
            .reachable_build_derivations(root)?
            .into_iter()
            .map(|derivation| derivation.id)
            .collect(),
    )
}

fn a_above_b_above_c() -> Vec<DiscoveredDerivation> {
    vec![
        walked(A, A_OUT, &[B]),
        walked(B, B_OUT, &[C]),
        walked(C, C_OUT, &[]),
    ]
}

#[tokio::test]
async fn b_a_recorded_batch_is_in_memory_after_commit() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;

    walk(&case, e1, a_above_b_above_c()).await;

    let root = case.db.id_of(A).await;
    let in_memory: BTreeSet<String> = case
        .ctx
        .memory
        .derivation_dependencies
        .reachable_build_derivations(root)
        .expect("the closure of A is in memory")
        .into_iter()
        .map(|derivation| derivation.hash)
        .collect();
    let walked_in_sql: BTreeSet<String> = input_closure_rows_after_commit(
        &case.db.connection(),
        &DependencyGraph::default(),
        &[root],
    )
    .await
    .unwrap()
    .into_iter()
    .filter(|row| row.derivation.is_some())
    .map(|row| row.hash)
    .collect();
    assert_eq!(in_memory.len(), 2, "B and C");
    assert_eq!(in_memory, walked_in_sql);
    case.finish().await;
}

#[tokio::test]
async fn a_recorded_edge_that_was_runtime_only_joins_the_closure() {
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
            .build_status(Queued)
            .runtime_depends_on(B)
            .derivation(B)
            .inputs_recorded()
            .job()
            .output(B_OUT),
    )
    .await;
    let graph = &case.ctx.memory.derivation_dependencies;
    load_evaluation_derivations(&case.db.connection(), graph, e1)
        .await
        .unwrap();
    let (a, b) = (case.db.id_of(A).await, case.db.id_of(B).await);
    assert_eq!(closure_ids(&case, a), Some(BTreeSet::new()), "before");

    walk(&case, e1, vec![walked(A, A_OUT, &[B])]).await;

    assert_eq!(closure_ids(&case, a), Some(BTreeSet::from([b])), "after");
    case.finish().await;
}

#[tokio::test]
async fn a_rolled_back_savepoint_publishes_none_of_its_startable_moves_or_probe_requests() {
    let case = Case::start(shape().evaluation(EvaluationId::now_v7())).await;
    case.ctx.memory.startable_set.take();
    case.probe_requests();
    let (kept, rolled_back) = (DerivationId::now_v7(), DerivationId::now_v7());

    case.run_in_transaction_with_limits(
        DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS,
        move |scoped| async move {
            scoped.memory.startable_set.enter([kept]);
            scoped.memory.probe_requests.send(vec![kept]);
            let outcome = in_savepoint(&scoped, "rolled_back_step", |inner| async move {
                inner.memory.startable_set.enter([rolled_back]);
                inner
                    .memory
                    .startable_set
                    .record(&[gradient_db::status::TransitionChange {
                        derivation: kept,
                        from: Queued,
                        to: BuildStatus::Building,
                    }]);
                inner.memory.probe_requests.send(vec![rolled_back]);
                Err::<(), _>(anyhow::anyhow!("the savepoint rolls back"))
            })
            .await;
            assert!(outcome.is_err());
            Ok(())
        },
    )
    .await
    .expect("the transaction around the rolled back savepoint commits");

    let moves = case.ctx.memory.startable_set.take();
    assert_eq!(moves.entered, std::collections::HashSet::from([kept]));
    assert!(moves.left.is_empty(), "{moves:?}");
    assert_eq!(case.probe_requests(), BTreeSet::from([kept]));
    case.finish().await;
}

#[tokio::test]
async fn a_failed_flush_attempt_publishes_none_of_its_staged_memory() {
    let case = Case::start(shape().evaluation(EvaluationId::now_v7())).await;
    case.ctx.memory.startable_set.take();
    case.probe_requests();
    let (first_attempt, second_attempt) = (DerivationId::now_v7(), DerivationId::now_v7());
    let attempts = &std::sync::atomic::AtomicU32::new(0);

    run_transaction_with_savepoint_retry(
        &case.ctx,
        DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS,
        move |scoped| async move {
            let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let staged = if attempt == 0 {
                first_attempt
            } else {
                second_attempt
            };
            scoped.memory.startable_set.enter([staged]);
            scoped.memory.probe_requests.send(vec![staged]);
            in_savepoint(&scoped, "failing_step", |_| async move {
                if attempt == 0 {
                    Err(anyhow::anyhow!("the step fails in the first attempt"))
                } else {
                    Ok(())
                }
            })
            .await
        },
    )
    .await
    .expect("the attempt with savepoints commits");

    assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 2);
    let moves = case.ctx.memory.startable_set.take();
    assert_eq!(
        moves.entered,
        std::collections::HashSet::from([second_attempt])
    );
    assert_eq!(case.probe_requests(), BTreeSet::from([second_attempt]));
    case.finish().await;
}

#[tokio::test]
async fn a_rolled_back_record_feeds_nothing_and_its_retry_feeds_once() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(e1)).await;
    let graph = &case.ctx.memory.derivation_dependencies;
    let batch = &case.tasked(e1, a_above_b_above_c()).await;

    case.run_in_transaction_with_limits(
        DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS,
        move |scoped| async move {
            let rolled_back = in_savepoint(&scoped, "rolled_back_step", |inner| async move {
                Case::walk_in(&inner, batch).await?;
                Err::<(), _>(anyhow::anyhow!("the savepoint rolls back"))
            })
            .await;
            assert!(rolled_back.is_err());
            Ok(())
        },
    )
    .await
    .expect("the transaction around the rolled back savepoint commits");
    assert_eq!(graph.len(), 0, "after the rolled back savepoint");

    let attempt_graph_and_staged_counts = &std::sync::Mutex::new(Vec::new());
    let retried = inject_error(
        &case,
        "40P01",
        Injection::Returned,
        1..=1,
        |scoped| async move {
            let staged_dependencies = &scoped.memory.derivation_dependencies;
            let published_len_and_staged_count =
                (graph.len(), staged_dependencies.staged_change_count());
            let walk_result = Case::walk_in(&scoped, batch).await;
            attempt_graph_and_staged_counts.lock().unwrap().push((
                published_len_and_staged_count.0,
                published_len_and_staged_count.1,
                staged_dependencies.staged_change_count(),
            ));
            walk_result
        },
    )
    .await;

    retried.result.expect("the retry commits");
    assert_eq!(retried.attempts, 2);
    let attempt_counts = attempt_graph_and_staged_counts.lock().unwrap().clone();
    let first_attempt_staged_count = attempt_counts[0].2;
    assert!(
        first_attempt_staged_count > 0,
        "the first attempt stages the batch"
    );
    assert_eq!(
        attempt_counts,
        [
            (0, 0, first_attempt_staged_count),
            (0, 0, first_attempt_staged_count)
        ],
        "the retry starts from an empty published graph and an empty staged buffer"
    );
    assert_eq!(graph.len(), 3, "A, B and C after the retry");
    assert_eq!(
        graph.evaluation_ids(),
        std::collections::HashSet::from([e1])
    );
    case.finish().await;
}
