/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;

use gradient_entity::build::BuildStatus;
use gradient_entity::build_job;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::EvaluationId;
use gradient_fixtures::database::TestDependencyLink;
use gradient_fixtures::shape::{Shape, shape};
use gradient_wire::types::DiscoveredDerivation;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

use super::{
    A, A_OUT, B, B_OUT, C, C_OUT, Case, D, D_OUT, N, chain, chain_done, drv, nar, narinfo,
    with_attr, with_output, with_references,
};

fn walk_of_a(dependencies: &[&str]) -> Vec<DiscoveredDerivation> {
    vec![with_attr(with_output(drv(A, dependencies), A_OUT), "pkg.a")]
}

#[tokio::test]
async fn x01_two_projects_share_the_rows_of_a_graph_and_finish_through_the_same_builds() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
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
            .evaluation(e2)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(A)
            .entry_point("pkg.a")
            .job()
            .derivation(B)
            .job(),
    )
    .await;

    case.upstream_probed(&[B]).await;

    assert_eq!(
        case.sb(B).await.status,
        BuildStatus::Queued,
        "after 1: sb(B).status"
    );
    assert_eq!(
        case.counters(e1).await,
        [2, 2, 0, 1, 0],
        "after 1: counters(E1)"
    );
    assert_eq!(
        case.counters(e2).await,
        [2, 2, 0, 1, 0],
        "after 1: counters(E2)"
    );
    case.zero_drift("step 1").await;

    let assignment = case.assigned(e1, B, false).await;
    assert!(assignment.is_some(), "step 2: a worker takes B (X9)");
    case.build_started(B).await;
    case.commit_nar(with_references(nar(B_OUT, "b"), &[(B_OUT, "b")]))
        .await;
    case.build_completed(B).await;

    assert_eq!(
        case.sb(A).await.status,
        BuildStatus::Queued,
        "after 2: sb(A).status"
    );
    let attempts = case.attempts(B).await.len();
    assert_eq!(attempts, 1, "after 2: a single attempt of B");
    case.zero_drift("step 2").await;

    case.assigned(e1, A, false)
        .await
        .expect("a worker claims A");
    case.build_started(A).await;
    case.commit_nar(with_references(nar(A_OUT, "a"), &[(A_OUT, "a")]))
        .await;
    case.build_completed(A).await;

    assert_eq!(
        case.evaluation_status(e1).await,
        EvaluationStatus::Completed,
        "after 3: evaluation(E1).status"
    );
    assert_eq!(
        case.evaluation_status(e2).await,
        EvaluationStatus::Completed,
        "after 3: evaluation(E2).status"
    );
    case.zero_drift("step 3").await;
    case.finish().await;
}

#[tokio::test]
async fn x02_a_second_walk_with_an_extra_dependency_makes_the_first_evaluation_wait() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(chain_done(e1).evaluation(e2)).await;
    let version = case.gv(e1).await;

    case.walk(case.tasked(e2, walk_of_a(&[B, N])).await).await;

    assert_eq!(
        case.dependency_link(A, N).await,
        Some(TestDependencyLink::Build),
        "after 1: edge(A,N)"
    );
    assert!(
        !case.derivation(N).await.inputs_recorded,
        "after 1: derivation(N) is a stub"
    );
    assert!(
        case.job(e2, N).await.is_some(),
        "after 1: build_job(E2,N) exists"
    );
    assert!(
        case.job(e1, N).await.is_some(),
        "after 1: build_job(E1,N) exists, E1 reaches N through A (I12)"
    );
    let (top, added) = (case.sb(A).await, case.sb(N).await);
    assert_eq!(top.status, BuildStatus::Created, "after 1: sb(A).status");
    assert_eq!(top.blocking_deps, 1, "after 1: sb(A).blocking_deps");
    assert_eq!(
        case.derivation(A).await.unrecorded_input_closure_count,
        1,
        "after 1: derivation(A).unrecorded_input_closure_count"
    );
    assert_eq!(added.status, BuildStatus::Created, "after 1: sb(N).status");
    assert!(added.wanted, "after 1: sb(N).wanted");
    assert!(case.gv(e1).await > version, "after 1: gv(E1) rose");
    assert_eq!(
        case.counters(e1).await,
        [3, 2, 0, 0, 0],
        "after 1: counters(E1)"
    );
    assert_eq!(
        case.counters(e2).await,
        [3, 2, 0, 0, 0],
        "after 1: counters(E2), B is Completed (weak spot 5)"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn x03_a_hit_of_a_project_makes_the_build_a_passthrough_for_the_other_project_too() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        chain(e1)
            .evaluation(e2)
            .derivation(A)
            .entry_point("pkg.a")
            .job()
            .derivation(B)
            .job(),
    )
    .await;

    case.upstream_hits(&[(B_OUT, narinfo(&[(B_OUT, "b")]))])
        .await;

    let hit = case.sb(B).await;
    assert_eq!(hit.status, BuildStatus::Queued, "after 1: sb(B).status");
    assert!(hit.cache_available, "after 1: sb(B).cache_available");
    assert_eq!(
        case.counters(e1).await,
        [2, 2, 0, 1, 0],
        "after 1: counters(E1)"
    );
    assert_eq!(
        case.counters(e2).await,
        [2, 2, 0, 1, 0],
        "after 1: counters(E2)"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn x04_a_later_evaluation_over_a_finished_graph_completes_at_stream_end_without_a_build() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        chain_done(e1)
            .derivation(A)
            .build_status(BuildStatus::Completed)
            .cached_output(A)
            .evaluation_status(EvaluationStatus::Completed)
            .evaluation(e2),
    )
    .await;

    let report = case.walk(case.tasked(e2, walk_of_a(&[B])).await).await;

    assert_eq!(
        case.counters(e2).await,
        [2, 0, 0, 0, 0],
        "after 1: counters(E2)"
    );
    assert!(!case.sb(A).await.wanted, "after 1: sb(A).wanted");
    assert!(
        report.to_probe.is_empty(),
        "after 1: report.to_probe == []: {:?}",
        report.to_probe
    );
    case.zero_drift("step 1").await;

    case.stream_completed(e2).await;

    assert_eq!(
        case.evaluation_status(e2).await,
        EvaluationStatus::Completed,
        "after 2: evaluation(E2).status"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn x05_a_later_evaluation_asks_the_probe_again_about_an_earlier_miss() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        shape()
            .evaluation(e1)
            .with_http_upstream()
            .derivation(B)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .build_status(BuildStatus::Skipped)
            .evaluation(e2)
            .with_http_upstream(),
    )
    .await;
    let before_e2 = gradient_fixtures::test_date() - chrono::Duration::days(1);
    case.override_sb(B, |build| build.probed_at = Some(before_e2))
        .await;

    let report = case.walk(case.tasked(e2, walk_of_a(&[B])).await).await;

    assert!(!case.sb(B).await.probed, "after 1: sb(B).probed");
    let missed = case.ids(&[B]).await;
    assert!(
        missed.iter().all(|b| report.to_probe.contains(b)),
        "after 1: report.to_probe holds B: {:?}",
        report.to_probe
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn x05b_aborted_shared_build_forgets_earlier_miss() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        shape()
            .evaluation(e1)
            .with_http_upstream()
            .evaluation_status(EvaluationStatus::Aborted)
            .derivation(B)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .build_status(BuildStatus::Aborted)
            .evaluation(e2)
            .with_http_upstream(),
    )
    .await;
    let before_e2 = gradient_fixtures::test_date() - chrono::Duration::days(1);
    case.override_sb(B, |build| build.probed_at = Some(before_e2))
        .await;

    let b_as_entry_point = vec![with_attr(with_output(drv(B, &[]), B_OUT), "pkg.b")];
    let report = case.walk(case.tasked(e2, b_as_entry_point).await).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.probed, b.wanted, b.status),
        (false, true, BuildStatus::Created),
        "after 1: sb(B) {{probed, wanted, status}}"
    );
    assert!(
        case.ids(&[B])
            .await
            .iter()
            .all(|b| report.to_probe.contains(b)),
        "after 1: report.to_probe holds B: {:?}",
        report.to_probe
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn later_evaluation_keeps_miss_and_probes_shared_build_again() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        shape()
            .evaluation(e1)
            .with_http_upstream()
            .evaluation_status(EvaluationStatus::Building)
            .derivation(B)
            .inputs_recorded()
            .entry_point("pkg.b")
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .build_status(BuildStatus::Queued)
            .evaluation(e2)
            .with_http_upstream(),
    )
    .await;
    let before_e2 = gradient_fixtures::test_date() - chrono::Duration::days(1);
    case.override_sb(B, |build| build.probed_at = Some(before_e2))
        .await;

    let report = case.walk(case.tasked(e2, walk_of_a(&[B])).await).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.probed, b.wanted, b.status),
        (true, true, BuildStatus::Created),
        "after 1: sb(B) {{probed, wanted, status}}"
    );
    assert!(
        case.ids(&[B])
            .await
            .iter()
            .all(|b| report.to_probe.contains(b)),
        "after 1: report.to_probe holds B: {:?}",
        report.to_probe
    );
    case.zero_drift("step 1").await;

    case.upstream_probed(&[B]).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.probed, b.cache_available, b.status),
        (true, false, BuildStatus::Queued),
        "after 2: sb(B) {{probed, cache_available, status}}"
    );
    assert!(
        b.probed_at
            .is_some_and(|answered| answered > gradient_fixtures::test_date()),
        "after 2: sb(B).probed_at is newer than both evaluations"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn later_evaluation_without_upstream_marks_shared_build_missed_again() {
    let (e1, e2) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(
        shape()
            .evaluation(e1)
            .evaluation_status(EvaluationStatus::Building)
            .derivation(B)
            .inputs_recorded()
            .entry_point("pkg.b")
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .build_status(BuildStatus::Queued)
            .evaluation(e2),
    )
    .await;
    let before_e2 = gradient_fixtures::test_date() - chrono::Duration::days(1);
    case.override_sb(B, |build| build.probed_at = Some(before_e2))
        .await;

    let report = case.walk(case.tasked(e2, walk_of_a(&[B])).await).await;

    let b = case.sb(B).await;
    assert_eq!(
        (b.probed, b.status),
        (true, BuildStatus::Queued),
        "after 1: sb(B) {{probed, status}}"
    );
    assert!(
        b.probed_at
            .is_some_and(|answered| answered > gradient_fixtures::test_date()),
        "after 1: sb(B).probed_at is newer than both evaluations"
    );
    assert!(
        case.ids(&[B])
            .await
            .iter()
            .all(|b| !report.to_probe.contains(b)),
        "after 1: report.to_probe lacks B: {:?}",
        report.to_probe
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

async fn delete_build_job_rows_for_derivation_paths_in_evaluation(
    case: &Case,
    evaluation: EvaluationId,
    paths: &[&str],
) {
    build_job::Entity::delete_many()
        .filter(build_job::Column::Evaluation.eq(evaluation))
        .filter(build_job::Column::Derivation.is_in(case.ids(paths).await))
        .exec(&case.db.connection())
        .await
        .expect("The test deleted the row from build_job.");
}

#[tokio::test]
async fn x06_per_evaluation_adoption_names_open_shared_builds_b_and_d_when_walk_stops_at_named_c_and_c_starts_another_walk()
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
            .runtime_depends_on(B)
            .derivation(B)
            .inputs_recorded()
            .job()
            .output(B_OUT)
            .runtime_depends_on(C)
            .derivation(C)
            .inputs_recorded()
            .job()
            .output(C_OUT)
            .runtime_depends_on(D)
            .derivation(D)
            .inputs_recorded()
            .job()
            .output(D_OUT),
    )
    .await;
    delete_build_job_rows_for_derivation_paths_in_evaluation(&case, e1, &[B, D]).await;

    let adopted = gradient_db::graph::reachability::adopt_pending_closure(&case.ctx.worker_db, e1)
        .await
        .expect("The adoption for the evaluation ran.");

    let expected: BTreeSet<_> = case
        .ids(&[B, D])
        .await
        .into_iter()
        .map(|derivation| (e1, derivation))
        .collect();
    assert_eq!(
        adopted.pairs.into_iter().collect::<BTreeSet<_>>(),
        expected,
        "After 1: adopted == [(E1, B), (E1, D)]"
    );
    case.finish().await;
}

fn evaluation_seed_graph(older: EvaluationId, newer: EvaluationId) -> Shape {
    shape()
        .evaluation(older)
        .evaluation_status(EvaluationStatus::Building)
        .with_http_upstream()
        .derivation(C)
        .inputs_recorded()
        .entry_point("pkg.c")
        .job()
        .probed()
        .drv_cached()
        .output(C_OUT)
        .depends_on(D)
        .derivation(D)
        .inputs_recorded()
        .entry_point("pkg.d")
        .job()
        .probed()
        .drv_cached()
        .output(D_OUT)
        .build_status(BuildStatus::Queued)
        .evaluation(newer)
        .with_http_upstream()
}

async fn assert_new_eval_has_four_build_jobs(case: &Case, newer: EvaluationId) {
    for path in [A, B, C, D] {
        assert!(
            case.job(newer, path).await.is_some(),
            "the newer evaluation names {path}"
        );
    }
}

#[tokio::test]
async fn newer_evaluation_records_dependency_below_known_build() {
    let (older, newer) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(evaluation_seed_graph(older, newer)).await;
    assert!(case.sb(D).await.wanted, "before 1: sb(D).wanted");

    let mut batch = walk_of_a(&[B]);
    batch.push(with_output(drv(B, &[C]), B_OUT));
    case.walk(case.tasked(newer, batch).await).await;
    case.upstream_probed(&[A, B, C]).await;

    assert!(case.sb(B).await.wanted, "after 1: sb(B).wanted");
    assert_new_eval_has_four_build_jobs(&case, newer).await;
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn late_cache_probe_creates_child_build_job() {
    let (older, newer) = (EvaluationId::now_v7(), EvaluationId::now_v7());
    let case = Case::start(evaluation_seed_graph(older, newer)).await;
    case.sql(&format!(
        "UPDATE derivation_build SET probed = false, probed_at = NULL WHERE derivation = '{}'",
        case.db.id_of(C).await
    ))
    .await;

    let mut batch = walk_of_a(&[B]);
    batch.push(with_output(drv(B, &[C]), B_OUT));
    case.walk(case.tasked(newer, batch).await).await;
    case.upstream_probed(&[A, B]).await;
    case.upstream_probed(&[C]).await;

    assert_new_eval_has_four_build_jobs(&case, newer).await;
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn test_batch_insert_sorts_by_derivation_id() {
    let evaluation = EvaluationId::now_v7();
    let case = Case::start(shape().evaluation(evaluation)).await;
    let paths: Vec<String> = (0..16)
        .map(|index| format!("{index:0>32}-package-{index}.drv"))
        .collect();

    let batch = paths.iter().map(|path| drv(path, &[])).collect();
    case.walk(case.tasked(evaluation, batch).await).await;

    for table in ["derivation_build", "build_job"] {
        let row = format!("SELECT derivation::text FROM {table} ORDER BY");
        let inserted = case.db.texts(&format!("{row} id")).await;
        let sorted = case.db.texts(&format!("{row} derivation")).await;
        assert_eq!(inserted.len(), paths.len(), "{table}");
        assert_eq!(inserted, sorted, "{table}");
    }
    case.finish().await;
}
