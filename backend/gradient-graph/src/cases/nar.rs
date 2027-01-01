/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;
use std::time::Duration;

use gradient_db::graph::closure::transitive_closure_sizes;
use gradient_db::scheduling::dependency_graph::{DependencyGraph, EvaluationDerivation};
use gradient_entity::build::BuildStatus::{Building, Completed, Created, Queued, Skipped};
use gradient_entity::build_attempt::AttemptOutcome;
use gradient_entity::cached_path;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::EvaluationId;
use gradient_entity::store_path_content_producer::CacheUploadChannel;
use gradient_fixtures::database::TestDependencyLink;
use gradient_fixtures::shape::{Shape, shape};
use gradient_storage::UploadedStorePathAndContentAddress;
use gradient_wire::content_addressed_store_path_from_name_address_references::path_for;
use harmonia_store_content_address::ContentAddress;
use harmonia_store_path::StorePathSet;
use harmonia_utils_hash::{Hash, Sha256};
use sea_orm::sea_query::LockType;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect, TransactionTrait};

use super::two_writers::{pause_before_commit, until_paused};
use super::writer::{
    TEST_PARENT_DERIVATIONS_WAITING, add_parent_derivations, count_queued_parent_builds,
    parent_derivation_ids, parents_waiting_on_building_d, wait_for_unblocked_parents,
};
use super::{
    A, A_OUT, B, B_OUT, B_OUT2, C, C_OUT, Case, D, D_OUT, F_OUT, F1, F2, M, M_OUT,
    NOTE_TRANSACTIONS, P, P_OUT, SOURCE, X, X_OUT, assert_only_unstored_outputs, chain, chain_done,
    commit_of, drv, drv_nar, nar, reported_output, together, transactions_writing, with_attr,
    with_output, with_verified_content_from_nar_bytes,
};
use crate::messages::{
    NarCommit, NarCommitContent, NarCommitted, QueuedBuildOutput, StoredContentProducer,
};
use gradient_util::telemetry::metric::GRAPH_TRANSACTION_MS;

fn chain_with_b_building(evaluation: EvaluationId) -> Shape {
    chain(evaluation)
        .derivation(B)
        .build_status(Building)
        .attempt(AttemptOutcome::Running, None)
}

fn chain_with_b_building_open_dispatch_two_outputs(evaluation: EvaluationId) -> Shape {
    chain_with_b_building(evaluation)
        .named_output(B_OUT2, "dev")
        .open_assignment()
}

async fn store_compressed_nar(
    case: &Case,
    evaluation: EvaluationId,
    commit: NarCommit,
) -> NarCommit {
    let commit = NarCommit {
        producer: case
            .make_worker_producer_for_evaluation_project(evaluation)
            .await,
        ..commit
    };
    crate::testing::write_commit_compressed_object_to_object_storage(&case.ctx, &commit).await;
    commit
}

const DERIVATION_BUILD_UPDATE_TRANSACTION_TRIGGER_SQL: &str = "
    CREATE TRIGGER note_derivation_build AFTER UPDATE ON derivation_build
        FOR EACH ROW EXECUTE FUNCTION note_transaction();
";

async fn count_derivation_build_transactions(case: &Case) -> usize {
    transactions_writing(case, "derivation_build")
        .await
        .into_iter()
        .collect::<BTreeSet<_>>()
        .len()
}

fn runtime_chain_below_x(evaluation: EvaluationId) -> Shape {
    shape()
        .evaluation(evaluation)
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
        .drv_cached()
        .output(A_OUT)
        .build_status(Completed)
        .runtime_depends_on(B)
        .derivation(B)
        .inputs_recorded()
        .job()
        .probed()
        .drv_cached()
        .output(B_OUT)
        .build_status(Completed)
        .runtime_depends_on(C)
        .derivation(C)
        .inputs_recorded()
        .job()
        .probed()
        .drv_cached()
        .output(C_OUT)
        .build_status(Completed)
}

async fn end_state_of_the_runtime_chain(case: &Case, evaluation: EvaluationId) -> Vec<String> {
    let mut state = Vec::new();
    for path in [X, A, B, C] {
        let build = case.sb(path).await;
        let queue = (build.status, build.cache_available, build.probed);
        let closure = (build.fetchable, build.missing_runtime_deps);
        let cached = case.output_stored(path, "out").await;
        let pending = (build.blocking_deps, build.attempt);
        let columns = format!("{queue:?} {closure:?} {pending:?} {cached}");
        state.push(format!("{path}: {columns}"));
    }

    for (from, to) in [(X, A), (A, B), (B, C)] {
        let kind = case.dependency_link(from, to).await;
        state.push(format!("{from} to {to}: {kind:?}"));
    }

    for hash in [A_OUT, B_OUT, C_OUT] {
        let path = case.cached_path(hash).await;
        state.push(format!("{hash}: {:?}", path.references));
    }

    state.push(format!("sb(X).wanted: {}", case.sb(X).await.wanted));
    state.push(format!("counters: {:?}", case.counters(evaluation).await));
    state
}

#[tokio::test]
async fn n01_committing_the_output_of_a_completed_leaf_makes_it_fetchable_and_queues_the_parent() {
    let e1 = EvaluationId::now_v7();
    let seed = chain(e1).derivation(B).build_status(Completed);
    let case = Case::start_with_unstored_outputs(seed, 1).await;
    let gv = case.gv(e1).await;

    let facts = gradient_storage::compress_nar_bytes_and_verify_stream(b"fh");
    let report = case
        .commit_nar(with_verified_content_from_nar_bytes(
            commit_of(B_OUT, "b", &[(B_OUT, "b")]),
            b"fh",
        ))
        .await;

    let path = case.cached_path(B_OUT).await;
    assert_eq!(
        path.file_hash.as_deref(),
        Some(facts.file_hash()),
        "after 1: file_hash"
    );
    let references = Some(format!("{B_OUT}-b"));
    assert_eq!(path.references, references, "after 1: references");
    let signatures = case.signatures(B_OUT).await;
    assert!(signatures.is_empty(), "after 1: {signatures:?}");
    assert!(report.created, "after 1: report.created");
    let b = case.sb(B).await;
    let b = (b.status, b.missing_runtime_deps, b.fetchable);
    assert_eq!(b, (Completed, 0, true), "after 1: sb(B)");
    let a = case.queue_state(A).await;
    assert_eq!(a, (Queued, 0), "after 1: sb(A)");
    assert!(case.gv(e1).await > gv, "after 1: gv(E1) rose");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [2, 1, 0, 1, 0], "after 1: counters(E1)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn a_nar_commit_stores_its_size_and_the_next_admission_caches_it() {
    let e1 = EvaluationId::now_v7();
    let seed = chain(e1).derivation(B).build_status(Completed);
    let case = Case::start_with_unstored_outputs(seed, 1).await;
    let (a, b) = (case.db.id_of(A).await, case.db.id_of(B).await);
    let graph = DependencyGraph::default();
    let in_memory = |id, build_dependency_ids| EvaluationDerivation {
        id,
        hash: id.to_string(),
        name: "d".into(),
        drv_file_reported: true,
        build_dependency_ids,
    };
    graph.add_derivations(None, &[in_memory(a, vec![b]), in_memory(b, Vec::new())]);
    let nar_size = gradient_storage::compress_nar_bytes_and_verify_stream(b"fh").nar_size() as i64;

    case.commit_nar(with_verified_content_from_nar_bytes(
        commit_of(B_OUT, "b", &[]),
        b"fh",
    ))
    .await;
    transitive_closure_sizes(&case.db.connection(), &graph, &[a])
        .await
        .unwrap();

    assert_eq!(case.output_of(B, "out").await.nar_size, Some(nar_size));
    assert_eq!(graph.cached_output_bytes(b), Some(nar_size));
    case.finish().await;
}

#[tokio::test]
async fn n02_a_commit_before_completion_ends_in_the_state_of_a_commit_after_it() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain_with_b_building(e1)).await;

    case.commit_nar(commit_of(B_OUT, "b", &[(B_OUT, "b")]))
        .await;

    let b = case.sb(B).await;
    let b = (b.status, b.missing_runtime_deps, b.fetchable, b.wanted);
    assert_eq!(b, (Building, 0, false, true), "after 1: sb(B)");
    let stored = case.output_stored(B, "out").await;
    assert!(stored, "after 1: cached_path(output(B,out).hash) stored");
    let a = case.queue_state(A).await;
    assert_eq!(a, (Created, 1), "after 1: sb(A)");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [2, 2, 0, 0, 1], "after 1: counters(E1)");
    case.zero_drift("step 1").await;

    case.build_completed(B).await;

    let b = case.sb(B).await;
    let b = (b.status, b.missing_runtime_deps, b.fetchable);
    assert_eq!(b, (Completed, 0, true), "after 2: sb(B)");
    let outcome = case.latest_attempt(B).await.outcome;
    let built = AttemptOutcome::Built;
    assert_eq!(outcome, built, "after 2: attempt(B, latest).outcome");
    let stored = case.output_stored(B, "out").await;
    assert!(
        stored,
        "after 2: cached_path(output(B,out).hash) stored as in N01"
    );
    let a = case.queue_state(A).await;
    assert_eq!(a, (Queued, 0), "after 2: sb(A)");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [2, 1, 0, 1, 0], "after 2: counters(E1)");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn n03_with_two_outputs_the_producer_is_present_only_after_the_second_commit() {
    let e1 = EvaluationId::now_v7();
    let seed = chain(e1)
        .derivation(B)
        .named_output(B_OUT2, "dev")
        .build_status(Completed);

    let case = Case::start_with_unstored_outputs(seed, 2).await;

    case.commit_nar(commit_of(B_OUT, "b", &[(B_OUT, "b")]))
        .await;

    let stored = case.output_stored(B, "out").await;
    assert!(stored, "after 1: cached_path(output(B,out).hash) stored");
    assert!(!case.sb(B).await.fetchable, "after 1: sb(B).fetchable");
    let a = case.queue_state(A).await;
    assert_eq!(a, (Created, 1), "after 1: sb(A)");
    assert_only_unstored_outputs(case.drift().await, 1, "step 1");

    let dev = commit_of(B_OUT2, "b-dev", &[(B_OUT2, "b-dev"), (B_OUT, "b")]);
    case.commit_nar(dev).await;

    let b = case.closure_state(B).await;
    assert_eq!(b, (true, 0), "after 2: sb(B) fetchable, missing 0");
    let a = case.queue_state(A).await;
    assert_eq!(a, (Queued, 0), "after 2: sb(A)");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn n04_a_completing_leaf_completes_the_closures_up_a_runtime_chain_in_a_single_commit() {
    let e1 = EvaluationId::now_v7();
    let seed = runtime_chain_below_x(e1).cached_output(A).cached_output(B);
    let case = Case::start_with_unstored_outputs(seed, 1).await;

    case.commit_nar(commit_of(C_OUT, "c", &[(C_OUT, "c")]))
        .await;

    for path in [C, B, A] {
        let closure = case.closure_state(path).await;
        assert_eq!(closure, (true, 0), "after 1: {path} fetchable, missing 0");
    }

    let x = case.queue_state(X).await;
    assert_eq!(x, (Queued, 0), "after 1: sb(X)");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [4, 1, 0, 1, 0], "after 1: counters(E1)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn n05_the_commits_of_a_runtime_chain_end_in_the_same_state_in_every_order() {
    let commits = [
        commit_of(A_OUT, "a", &[(A_OUT, "a"), (B_OUT, "b")]),
        commit_of(B_OUT, "b", &[(B_OUT, "b"), (C_OUT, "c")]),
        commit_of(C_OUT, "c", &[(C_OUT, "c")]),
    ];

    let orders = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];

    let mut end_states = Vec::new();
    for order in orders {
        let e1 = EvaluationId::now_v7();
        let case = Case::start_with_unstored_outputs(runtime_chain_below_x(e1), 3).await;

        for (commit, unstored) in order.into_iter().zip([2, 1, 0]) {
            case.commit_nar(commits[commit].clone()).await;

            let line = format!("order {order:?}, {unstored} commits before the end");
            if unstored > 0 {
                let x = case.sb(X).await.status;
                assert_eq!(x, Created, "{line}: sb(X).status");
            }

            assert_only_unstored_outputs(case.drift().await, unstored, &line);
        }

        for path in [A, B, C] {
            let closure = case.closure_state(path).await;
            assert_eq!(closure, (true, 0), "order {order:?}, at the end: {path}");
        }

        let x = case.sb(X).await.status;
        assert_eq!(x, Queued, "order {order:?}, at the end: sb(X)");
        let counters = case.counters(e1).await;
        assert_eq!(counters, [4, 1, 0, 1, 0], "order {order:?}: counters");
        end_states.push(end_state_of_the_runtime_chain(&case, e1).await);
        case.finish().await;
    }

    for state in &end_states {
        assert_eq!(state, &end_states[0], "all six end states are equal");
    }
}

#[tokio::test]
async fn n06_a_reference_to_a_missing_path_leaves_the_producer_incomplete() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        chain_with_b_building(e1)
            .derivation(D)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(D_OUT)
            .build_status(Skipped),
    )
    .await;

    case.commit_nar(commit_of(B_OUT, "b", &[(B_OUT, "b"), (D_OUT, "d")]))
        .await;

    let edge = case.dependency_link(B, D).await;
    assert_eq!(
        edge,
        Some(TestDependencyLink::Runtime),
        "after 1: edge(B,D).kind"
    );
    let b = case.sb(B).await;
    let b = (b.status, b.missing_runtime_deps, b.fetchable);
    assert_eq!(b, (Building, 1, false), "after 1: sb(B)");
    let d = case.sb(D).await;
    let d = (d.status, d.attempt, d.wanted);
    assert_eq!(d, (Queued, 0, true), "after 1: sb(D)");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [3, 3, 0, 1, 1], "after 1: counters(E1)");
    case.zero_drift("step 1").await;

    case.build_completed(B).await;

    let b = case.sb(B).await;
    let b = (b.status, b.fetchable, b.wanted);
    assert_eq!(b, (Completed, false, true), "after 2: sb(B)");
    let a = case.queue_state(A).await;
    assert_eq!(a, (Created, 1), "after 2: sb(A)");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [3, 3, 0, 1, 0], "after 2: counters(E1)");
    case.zero_drift("step 2").await;

    case.commit_nar(commit_of(D_OUT, "d", &[(D_OUT, "d")]))
        .await;

    let d = case.sb(D).await;
    let d = (d.status, d.fetchable, d.missing_runtime_deps, d.wanted);
    assert_eq!(d, (Skipped, false, 0, false), "after 3: sb(D)");
    let b = case.sb(B).await;
    let b = (b.status, b.missing_runtime_deps, b.fetchable);
    assert_eq!(b, (Completed, 0, true), "after 3: sb(B)");
    let a = case.queue_state(A).await;
    assert_eq!(a, (Queued, 0), "after 3: sb(A)");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [3, 1, 0, 1, 0], "after 3: counters(E1)");
    case.zero_drift("step 3").await;
    case.finish().await;
}

#[tokio::test]
async fn commit_stores_references_sorted_and_without_duplicates_and_a_self_reference_adds_no_dependency()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start_with_unstored_outputs(
        shape()
            .evaluation(e1)
            .derivation(B)
            .inputs_recorded()
            .entry_point("pkg.b")
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .build_status(Completed)
            .runtime_depends_on(C)
            .derivation(C)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(C_OUT)
            .build_status(Completed)
            .cached_output(C),
        1,
    )
    .await;

    case.commit_nar(commit_of(B_OUT, "b", &[(C_OUT, "c"), (B_OUT, "b")]))
        .await;

    let references = case.cached_path(B_OUT).await.references;
    let given = Some(format!("{B_OUT}-b {C_OUT}-c"));
    assert_eq!(references, given, "after 1: references of B_OUT");
    let own = case.dependency_link(B, B).await;
    assert_eq!(own, None, "after 1: no edge(B,B)");
    let edge = case.dependency_link(B, C).await;
    assert_eq!(
        edge,
        Some(TestDependencyLink::Runtime),
        "after 1: edge(B,C).kind"
    );
    let b = case.closure_state(B).await;
    assert_eq!(b, (true, 0), "after 1: sb(B) fetchable, missing 0");
    let status = case.evaluation(e1).await.status;
    let evaluating = EvaluationStatus::EvaluatingDerivation;
    assert_eq!(status, evaluating, "after 1: evaluation(E1).status");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn n09_a_single_path_backs_every_output_with_its_hash_and_both_producers_are_present() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start_with_unstored_outputs(
        shape()
            .evaluation(e1)
            .derivation(F1)
            .inputs_recorded()
            .entry_point("pkg.f1")
            .job()
            .probed()
            .drv_cached()
            .output(F_OUT)
            .build_status(Completed)
            .derivation(F2)
            .inputs_recorded()
            .entry_point("pkg.f2")
            .job()
            .probed()
            .drv_cached()
            .output(F_OUT)
            .build_status(Queued),
        1,
    )
    .await;

    case.commit_nar(commit_of(F_OUT, "f1", &[(F_OUT, "f1")]))
        .await;

    for path in [F1, F2] {
        let stored = case.output_stored(path, "out").await;
        assert!(
            stored,
            "after 1: cached_path(output({path},out).hash) stored"
        );
    }

    assert!(case.sb(F1).await.fetchable, "after 1: sb(F1).fetchable");
    let f2 = case.sb(F2).await;
    let f2 = (f2.status, f2.fetchable, f2.missing_runtime_deps, f2.wanted);
    assert_eq!(f2, (Queued, false, 0, true), "after 1: sb(F2)");
    let counters = case.counters(e1).await;
    assert_eq!(counters, [2, 1, 0, 1, 0], "after 1: counters(E1)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn n10_a_drv_commit_queues_its_owner_only_when_the_other_conditions_are_met() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start_with_unstored_outputs(
        shape()
            .evaluation(e1)
            .derivation(A)
            .inputs_recorded()
            .entry_point("pkg.a")
            .job()
            .probed()
            .output(A_OUT)
            .depends_on(B)
            .derivation(B)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .build_status(Completed),
        1,
    )
    .await;

    let (a_drv, _) = A.split_once('-').expect("A is a drv path");

    case.commit_nar(drv_nar(A)).await;

    let stored = case.find_cached_path(a_drv).await;
    assert!(stored.is_some(), "after 1: cached_path(A.drv) exists");
    let a = case.queue_state(A).await;
    assert_eq!(a, (Created, 1), "after 1: sb(A)");
    assert_only_unstored_outputs(case.drift().await, 1, "step 1");

    case.commit_nar(commit_of(B_OUT, "b", &[(B_OUT, "b")]))
        .await;

    let a = case.queue_state(A).await;
    assert_eq!(a, (Queued, 0), "after 2: sb(A)");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn n11_a_reference_onto_a_buildtime_edge_makes_it_both_and_a_runtime_dependency() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start_with_unstored_outputs(
        shape()
            .evaluation(e1)
            .derivation(X)
            .inputs_recorded()
            .entry_point("pkg.x")
            .job()
            .probed()
            .drv_cached()
            .output(X_OUT)
            .depends_on(P)
            .derivation(P)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(P_OUT)
            .build_status(Completed)
            .depends_on(D)
            .depends_on(M)
            .derivation(D)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(D_OUT)
            .build_status(Completed)
            .cached_output(D)
            .derivation(M)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(M_OUT)
            .build_status(Completed),
        2,
    )
    .await;

    let references = [(P_OUT, "p"), (D_OUT, "d"), (M_OUT, "m")];
    case.commit_nar(commit_of(P_OUT, "p", &references)).await;

    for dependency in [D, M] {
        let edge = case.dependency_link(P, dependency).await;
        let line = format!("after 1: edge(P,{dependency}).kind");
        assert_eq!(edge, Some(TestDependencyLink::Both), "{line}");
    }

    let p = case.queue_state(P).await;
    assert_eq!(p, (Completed, 1), "after 1: sb(P) status, blocking_deps");
    let p = case.closure_state(P).await;
    assert_eq!(p, (false, 1), "after 1: sb(P) fetchable, missing 1");
    let x = case.queue_state(X).await;
    assert_eq!(x, (Created, 1), "after 1: sb(X)");
    assert!(case.sb(M).await.wanted, "after 1: sb(M).wanted");
    assert_only_unstored_outputs(case.drift().await, 1, "step 1");
    let end = case.finish_with_drift().await;
    assert_only_unstored_outputs(end, 1, "the end");
}

#[tokio::test]
async fn n12_a_path_nobody_produces_is_stored_without_edges_and_marks_no_output() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1)).await;
    let mut before = case.rows().await;
    let paths_of_chain = before.remove("cached_path").unwrap_or_default();

    let report = case.commit_nar(nar(SOURCE, "source")).await;

    let stored = case.cached_path(SOURCE).await;
    assert!(report.created, "after 1: report.created");
    let mut after = case.rows().await;
    let paths = after.remove("cached_path").unwrap_or_default();
    assert_eq!(after, before, "after 1: CHAIN rows and edges unchanged");
    let stored_before = paths_of_chain.len();
    assert_eq!(paths.len(), stored_before + 1, "after 1: {paths:?}");
    let all = paths_of_chain.iter().all(|row| paths.contains(row));
    assert!(all, "after 1: the cached paths of CHAIN are unchanged");
    case.zero_drift("step 1").await;

    let report = case.commit_nar(nar(SOURCE, "source")).await;

    assert!(!report.created, "after 2: report.created");
    let row = case.cached_path(SOURCE).await;
    assert_eq!(row, stored, "after 2: row unchanged");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn a_server_computed_commit_of_a_stored_unverified_variant_marks_its_store_path_server_computed()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1)).await;
    let contents = b"source";
    let nar_bytes = gradient_util::nar::single_file_nar(contents, false);
    let content_address = ContentAddress::Flat(Hash::SHA256(Sha256::digest(contents)));
    let store_path = format!(
        "/nix/store/{}",
        path_for("source", &content_address, &StorePathSet::new()).unwrap()
    );
    let hash = &store_path["/nix/store/".len()..][..32];
    let unverified = NarCommit {
        store_path: store_path.clone(),
        ca: Some(content_address.to_string()),
        ..with_verified_content_from_nar_bytes(nar(SOURCE, "source"), &nar_bytes)
    };

    let first = case.commit_nar(unverified.clone()).await;

    assert!(first.created, "after 1: report.created");
    assert!(!case.cached_path(hash).await.server_computed_store_path);
    let (_, facts) = gradient_storage::compress_nar_and_compute_hashes_and_sizes(
        &nar_bytes,
        &[],
        UploadedStorePathAndContentAddress {
            store_path: &store_path,
            content_address: Some(content_address),
        },
    )
    .unwrap();
    assert!(facts.server_computed_store_path());

    let second = case
        .commit_nar(NarCommit {
            content: NarCommitContent::ServerComputedNarAndCompressedFileHashesAndSizes(facts),
            ..unverified
        })
        .await;

    assert!(!second.created, "after 2: report.created");
    assert_eq!(second.cached_path, first.cached_path);
    assert!(case.cached_path(hash).await.server_computed_store_path);
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn a_verified_content_address_is_added_to_the_same_nar_stored_without_one() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain(e1)).await;
    let contents = b"source";
    let nar_bytes = gradient_util::nar::single_file_nar(contents, false);
    let content_address = ContentAddress::Flat(Hash::SHA256(Sha256::digest(contents)));
    let store_path = format!(
        "/nix/store/{}",
        path_for("source", &content_address, &StorePathSet::new()).unwrap()
    );
    let hash = &store_path["/nix/store/".len()..][..32];
    let unverified = NarCommit {
        store_path: store_path.clone(),
        ca: None,
        ..with_verified_content_from_nar_bytes(nar(SOURCE, "source"), &nar_bytes)
    };

    let first = case.commit_nar(unverified.clone()).await;

    assert!(first.created, "after 1: report.created");
    assert_eq!(case.cached_path(hash).await.ca, None);
    let (_, facts) = gradient_storage::compress_nar_and_compute_hashes_and_sizes(
        &nar_bytes,
        &[],
        UploadedStorePathAndContentAddress {
            store_path: &store_path,
            content_address: Some(content_address),
        },
    )
    .unwrap();
    assert!(facts.server_computed_store_path());

    let second = case
        .commit_nar(NarCommit {
            content: NarCommitContent::ServerComputedNarAndCompressedFileHashesAndSizes(facts),
            ca: Some(content_address.to_string()),
            ..unverified
        })
        .await;

    assert!(!second.created, "after 2: report.created");
    assert_eq!(second.cached_path, first.cached_path);
    let stored = case.cached_path(hash).await;
    assert!(stored.server_computed_store_path);
    assert_eq!(stored.ca, Some(content_address.to_string()));
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn n13_a_dependency_landing_in_the_same_flush_as_its_referrer_counts_for_it_once() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start_with_unstored_outputs(
        shape()
            .evaluation(e1)
            .derivation(X)
            .inputs_recorded()
            .entry_point("pkg.x")
            .job()
            .probed()
            .drv_cached()
            .output(X_OUT)
            .depends_on(P)
            .derivation(P)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(P_OUT)
            .build_status(Completed)
            .depends_on(D)
            .depends_on(M)
            .derivation(D)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(D_OUT)
            .build_status(Completed)
            .derivation(M)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(M_OUT)
            .build_status(Completed),
        3,
    )
    .await;

    let referrer = commit_of(P_OUT, "p", &[(P_OUT, "p"), (D_OUT, "d"), (M_OUT, "m")]);
    let dependency = commit_of(D_OUT, "d", &[(D_OUT, "d")]);
    let (p, d) = tokio::join!(
        case.commit_nar_result(referrer),
        case.commit_nar_result(dependency)
    );
    p.expect("after 1: P_OUT is committed");
    d.expect("after 1: D_OUT is committed");

    let d = case.closure_state(D).await;
    assert_eq!(d, (true, 0), "after 1: sb(D) fetchable, missing 0");
    let p = case.closure_state(P).await;
    assert_eq!(p, (false, 1), "after 1: sb(P) waits for M");
    let x = case.queue_state(X).await;
    assert_eq!(x, (Created, 1), "after 1: sb(X)");
    assert_only_unstored_outputs(case.drift().await, 1, "step 1");
    let end = case.finish_with_drift().await;
    assert_only_unstored_outputs(end, 1, "the end");
}

#[tokio::test]
async fn n14_committing_nar_of_unneeded_output_keeps_missing_runtime_dep_count_of_referencing_complete_shared_build_at_zero()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .derivation(D)
            .inputs_recorded()
            .entry_point("pkg.d")
            .job()
            .probed()
            .drv_cached()
            .output(D_OUT)
            .cached_output(D)
            .build_status(Completed)
            .runtime_depends_on_output(B, "out")
            .derivation(B)
            .inputs_recorded()
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .cached_output(B)
            .unneeded_output(B_OUT2, "dev")
            .build_status(Completed),
    )
    .await;
    let d = case.closure_state(D).await;
    assert_eq!(d, (true, 0), "after the seed: sb(D) fetchable, missing");

    case.commit_nar(commit_of(B_OUT2, "b-dev", &[(B_OUT2, "b-dev")]))
        .await;

    let b = case.closure_state(B).await;
    assert_eq!(b, (true, 0), "after 1: sb(B) fetchable, missing");
    let d = case.closure_state(D).await;
    assert_eq!(d, (true, 0), "after 1: sb(D) fetchable, missing");
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn the_cached_path_row_is_read_under_a_row_lock() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain_done(e1)).await;
    case.commit_nar(commit_of(B_OUT, "b", &[(B_OUT, "b")]))
        .await;
    let second_connection = case.db.connection();
    let locking = second_connection
        .begin()
        .await
        .expect("a transaction on a second connection");

    cached_path::Entity::find()
        .filter(cached_path::Column::Hash.eq(B_OUT))
        .filter(cached_path::Column::ServerComputedHashesAndSizes.eq(true))
        .lock(LockType::NoKeyUpdate)
        .one(&locking)
        .await
        .expect("the row lock is taken")
        .expect("the row of B_OUT");

    let report = {
        let commit = case.commit_nar(commit_of(B_OUT, "b", &[(B_OUT, "b")]));
        tokio::pin!(commit);
        let waiting = tokio::time::timeout(Duration::from_millis(200), &mut commit).await;
        assert!(waiting.is_err(), "the commit passed the lock: {waiting:?}");

        locking.commit().await.expect("the row lock is released");
        commit.await
    };

    assert!(!report.created, "the commit read the locked row");
    case.zero_drift("the commit").await;
    case.finish().await;
}

#[derive(Clone, Copy)]
enum CommitFunction {
    Single,
    Batch,
}

async fn commit_through(
    function: CommitFunction,
    scoped: &gradient_db::DbContext,
    commit: &NarCommit,
) -> anyhow::Result<crate::messages::NarCommitted> {
    let keys = crate::nar::find_object_keys_in_storage_at_batch_start(
        scoped,
        std::slice::from_ref(commit),
    )
    .await;
    match function {
        CommitFunction::Single => crate::nar::commit(scoped, commit, &keys).await,
        CommitFunction::Batch => {
            crate::nar::commit_batch(scoped, std::slice::from_ref(commit), &keys)
                .await?
                .pop()
                .ok_or_else(|| anyhow::anyhow!("the batch reported no commit"))
        }
    }
}

#[tokio::test]
async fn two_server_instances_committing_different_contents_of_the_same_path_at_once_take_its_runtime_parent_to_zero_missing_runtime_deps_and_not_below()
 {
    two_server_instances_commit_different_contents_of_the_same_path_at_once(CommitFunction::Single)
        .await;
}

#[tokio::test]
async fn two_server_instances_batch_committing_different_contents_of_the_same_path_at_once_take_its_runtime_parent_to_zero_missing_runtime_deps_and_not_below()
 {
    two_server_instances_commit_different_contents_of_the_same_path_at_once(CommitFunction::Batch)
        .await;
}

async fn two_server_instances_commit_different_contents_of_the_same_path_at_once(
    function: CommitFunction,
) {
    let e1 = EvaluationId::now_v7();
    let seed = shape()
        .evaluation(e1)
        .derivation(A)
        .inputs_recorded()
        .entry_point("pkg.a")
        .job()
        .probed()
        .drv_cached()
        .output(A_OUT)
        .cached_output(A)
        .build_status(Completed)
        .runtime_depends_on(B)
        .derivation(B)
        .inputs_recorded()
        .job()
        .probed()
        .drv_cached()
        .output(B_OUT)
        .build_status(Completed);
    let case = Case::start_with_unstored_outputs(seed, 1).await;
    assert_eq!(
        case.closure_state(A).await,
        (false, 1),
        "after the seed: sb(A)"
    );

    let mut commits = Vec::new();
    for content in [b"first content".as_slice(), b"second content"] {
        let commit = case
            .replace_nar_commit_placeholder_producer_with_first_project_worker_producer(
                with_verified_content_from_nar_bytes(commit_of(B_OUT, "b", &[]), content),
            )
            .await;
        crate::testing::write_commit_compressed_object_to_object_storage(&case.ctx, &commit).await;
        commits.push(commit);
    }
    let (first, second, second_waited) =
        commit_two_in_overlapping_transactions(&case, function, &commits).await;

    assert!(
        first.expect("the first commit").created,
        "the first commit created its row"
    );
    assert!(
        second.expect("the second commit").created,
        "the second commit created its row"
    );
    assert!(second_waited, "the second instance passed the first");
    assert_eq!(
        case.closure_state(A).await.1,
        0,
        "after both: sb(A).missing_runtime_deps"
    );
    case.zero_drift("both commits").await;
    case.finish().await;
}

async fn commit_two_in_overlapping_transactions(
    case: &Case,
    function: CommitFunction,
    commits: &[NarCommit],
) -> (
    anyhow::Result<crate::messages::NarCommitted>,
    anyhow::Result<crate::messages::NarCommitted>,
    bool,
) {
    let (first_committed, release_first) = (tokio::sync::Notify::new(), tokio::sync::Notify::new());
    let first = case.run_in_transaction_with_limits(
        crate::writer::DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS,
        |scoped| {
            let (commit, first_committed, release_first) =
                (&commits[0], &first_committed, &release_first);
            async move {
                let committed = commit_through(function, &scoped, commit).await?;
                first_committed.notify_one();
                release_first.notified().await;
                Ok(committed)
            }
        },
    );
    let second = async {
        first_committed.notified().await;
        let second = case.run_in_transaction_with_limits(
            crate::writer::DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS,
            |scoped| {
                let commit = &commits[1];
                async move { commit_through(function, &scoped, commit).await }
            },
        );
        tokio::pin!(second);
        let lock_waits = format!(
            "SELECT wait_event_type FROM pg_stat_activity WHERE datname = '{}' AND wait_event_type = 'Lock'",
            case.db.name()
        );
        while case.db.texts(&lock_waits).await.is_empty() {
            tokio::select! {
                passed = &mut second => {
                    release_first.notify_one();
                    return (passed, false);
                }
                () = tokio::time::sleep(Duration::from_millis(25)) => {}
            }
        }
        release_first.notify_one();
        (second.await, true)
    };
    let (first, (second, second_waited)) = tokio::join!(first, second);

    (first, second, second_waited)
}

#[tokio::test]
async fn two_server_instances_committing_the_same_content_of_a_drv_file_at_once_share_one_row() {
    for function in [CommitFunction::Single, CommitFunction::Batch] {
        let case = Case::start(shape()).await;
        let mut commits = Vec::new();
        for _ in 0..2 {
            let commit = with_verified_content_from_nar_bytes(
                NarCommit {
                    references: vec![format!("{SOURCE}-source")],
                    ..upload_commit(A_OUT, "package.drv")
                },
                b"derivation",
            );
            crate::testing::write_commit_compressed_object_to_object_storage(&case.ctx, &commit)
                .await;
            commits.push(commit);
        }

        let (first, second, second_waited) =
            commit_two_in_overlapping_transactions(&case, function, &commits).await;

        let first = first.expect("the first commit");
        let second = second.expect("the second commit takes the row of the first");
        assert!(second_waited, "the second instance passed the first");
        assert_eq!((first.created, second.created), (true, false));
        assert_eq!(second.cached_path, first.cached_path);
        assert_eq!(second.nar_object_storage_key, first.nar_object_storage_key);
        let rows = case
            .db
            .stored_contents_for_store_path_hash_oldest_first(A_OUT)
            .await;
        assert_eq!(rows.len(), 1, "cached_path rows of the drv file");
        case.zero_drift("both commits").await;
        case.finish().await;
    }
}

#[tokio::test]
async fn two_server_instances_committing_one_nar_with_different_references_or_content_address_keep_both_rows()
 {
    let ca = "text:sha256:006vc8gixyrcynsx4lz1qxingl0mdja3l0xw1nl0j73isg37x944";
    for function in [CommitFunction::Single, CommitFunction::Batch] {
        for (references, content_address) in [
            (vec![format!("{SOURCE}-source")], None),
            (Vec::new(), Some(ca.to_owned())),
        ] {
            let case = Case::start(shape()).await;
            let commits =
                [(Vec::new(), None), (references, content_address)].map(|(references, ca)| {
                    with_verified_content_from_nar_bytes(
                        NarCommit {
                            references,
                            ca,
                            ..upload_commit(A_OUT, "package.drv")
                        },
                        b"derivation",
                    )
                });
            for commit in &commits {
                crate::testing::write_commit_compressed_object_to_object_storage(&case.ctx, commit)
                    .await;
            }

            let (first, second, _) =
                commit_two_in_overlapping_transactions(&case, function, &commits).await;

            let first = first.expect("the first commit");
            let second = second.expect("the second commit");
            assert_eq!((first.created, second.created), (true, true));
            assert_ne!(second.cached_path, first.cached_path);
            let rows = case
                .db
                .stored_contents_for_store_path_hash_oldest_first(A_OUT)
                .await;
            let stored: std::collections::BTreeSet<_> = rows
                .iter()
                .map(|row| {
                    (
                        row.id,
                        row.references.clone().unwrap_or_default(),
                        row.ca.clone(),
                    )
                })
                .collect();
            let expected = [(&first, &commits[0]), (&second, &commits[1])]
                .into_iter()
                .map(|(committed, commit)| {
                    let content_address = commit.content_address().map(str::to_owned);
                    (
                        committed.cached_path,
                        commit.references.join(" "),
                        content_address,
                    )
                })
                .collect();
            assert_eq!(stored, expected);
            case.finish().await;
        }
    }
}

#[tokio::test]
async fn a_commit_stores_the_content_address_of_its_path() {
    let case = Case::start(shape()).await;
    let ca = "text:sha256:006vc8gixyrcynsx4lz1qxingl0mdja3l0xw1nl0j73isg37x944";

    case.commit_nar(NarCommit {
        ca: Some(ca.to_owned()),
        producer: StoredContentProducer::Upload {
            caches: Vec::new(),
            user: None,
            api_key: None,
            channel: CacheUploadChannel::RestHttpApiUpload,
        },
        ..nar(SOURCE, "source")
    })
    .await;

    let stored = case.cached_path(SOURCE).await.ca;
    assert_eq!(stored.as_deref(), Some(ca), "cached_path(SOURCE).ca");
    case.zero_drift("the commit").await;
    case.finish().await;
}

fn upload_commit(hash: &str, name: &str) -> NarCommit {
    NarCommit {
        producer: StoredContentProducer::Upload {
            caches: Vec::new(),
            user: None,
            api_key: None,
            channel: CacheUploadChannel::RestHttpApiUpload,
        },
        ..nar(hash, name)
    }
}

async fn awaiting_rows(case: &Case) -> Vec<gradient_entity::nar_awaiting_store_path::Model> {
    gradient_entity::nar_awaiting_store_path::Entity::find()
        .all(&case.ctx.worker_db)
        .await
        .expect("the awaiting rows are read")
}

#[tokio::test]
async fn nix_store_commit_creates_awaiting_row() {
    let case =
        Case::start_with_nar_store_kind(shape(), gradient_types::NarStoreKind::NixStore).await;

    let committed = case.commit_nar(upload_commit(SOURCE, "source")).await;

    let awaiting = awaiting_rows(&case).await;
    assert_eq!(awaiting.len(), 1);
    assert_eq!(awaiting[0].cached_path_id, committed.cached_path);
    assert_eq!(awaiting[0].attempts, 0);
    case.finish().await;
}

#[tokio::test]
async fn file_kind_commit_creates_no_awaiting_row() {
    let case = Case::start(shape()).await;

    case.commit_nar(upload_commit(SOURCE, "source")).await;

    assert!(awaiting_rows(&case).await.is_empty());
    case.finish().await;
}

#[tokio::test]
async fn nix_store_commit_of_a_reused_variant_creates_no_second_awaiting_row() {
    let case =
        Case::start_with_nar_store_kind(shape(), gradient_types::NarStoreKind::NixStore).await;

    case.commit_nar(upload_commit(SOURCE, "source")).await;
    case.commit_nar(upload_commit(SOURCE, "source")).await;

    assert_eq!(awaiting_rows(&case).await.len(), 1);
    case.finish().await;
}

fn added_to_store(
    committed: &crate::messages::NarCommitted,
    hash: &str,
    name: &str,
) -> crate::messages::CachedNarAddedToStore {
    crate::messages::CachedNarAddedToStore {
        cached_path_id: committed.cached_path,
        store_path: format!("/nix/store/{hash}-{name}"),
    }
}

#[tokio::test]
async fn added_to_store_clears_file_fields_and_returns_old_key() {
    let case =
        Case::start_with_nar_store_kind(shape(), gradient_types::NarStoreKind::NixStore).await;
    let committed = case.commit_nar(upload_commit(SOURCE, "source")).await;
    let message = added_to_store(&committed, SOURCE, "source");

    let freed = case
        .graph
        .send_cached_nar_added_to_store(message.clone())
        .await
        .expect("the import is recorded");

    assert_eq!(freed, Some(committed.nar_object_storage_key.clone()));
    assert!(
        !case
            .ctx
            .storage
            .nar_storage
            .exists(&committed.nar_object_storage_key)
            .await
            .expect("the storage answers")
    );
    let row = case.cached_path(SOURCE).await;
    assert_eq!(row.nar_object_storage_key, message.store_path);
    assert_eq!(row.file_hash, None);
    assert_eq!(row.file_size, None);
    assert!(awaiting_rows(&case).await.is_empty());

    let again = case
        .graph
        .send_cached_nar_added_to_store(message)
        .await
        .expect("a repeated message is accepted");
    assert_eq!(again, None);
    case.finish().await;
}

#[tokio::test]
async fn added_to_store_keeps_key_shared_by_other_row() {
    let case =
        Case::start_with_nar_store_kind(shape(), gradient_types::NarStoreKind::NixStore).await;
    let first = case.commit_nar(upload_commit(SOURCE, "source")).await;
    let second = case.commit_nar(upload_commit(F_OUT, "f")).await;
    cached_path::Entity::update_many()
        .col_expr(
            cached_path::Column::NarObjectStorageKey,
            sea_orm::sea_query::Expr::value(first.nar_object_storage_key.clone()),
        )
        .filter(cached_path::Column::Id.eq(second.cached_path))
        .exec(&case.ctx.worker_db)
        .await
        .expect("the second row shares the key");

    let freed = case
        .graph
        .send_cached_nar_added_to_store(added_to_store(&first, SOURCE, "source"))
        .await
        .expect("the import is recorded");

    assert_eq!(freed, None);
    assert!(
        case.ctx
            .storage
            .nar_storage
            .exists(&first.nar_object_storage_key)
            .await
            .expect("the storage answers")
    );
    case.finish().await;
}

fn never_copy_upstream_graph(
    e1: EvaluationId,
    never_copy: gradient_entity::ids::CacheUpstreamId,
) -> Shape {
    use gradient_entity::cache_upstream::CacheUpstreamKind;
    use gradient_entity::ids::CacheId;
    use gradient_entity::project_cache::CacheSubscriptionMode;

    shape()
        .evaluation(e1)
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
        .drv_cached()
        .output(A_OUT)
        .build_status(Completed)
        .runtime_depends_on(B)
        .derivation(B)
        .inputs_recorded()
        .job()
        .probed()
        .drv_cached()
        .output(B_OUT)
        .build_status(Building)
        .attempt(AttemptOutcome::Running, None)
        .derivation(C)
        .inputs_recorded()
        .job()
        .probed()
        .drv_cached()
        .output(C_OUT)
        .build_status(Completed)
        .cached_output(A)
        .cached_output(C)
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
}

fn build_verified_upstream_nar_info(
    never_copy: gradient_entity::ids::CacheUpstreamId,
    hash: &str,
    references: &[(&str, &str)],
) -> gradient_db::caches::upstream::VerifiedUpstreamNarInfo {
    let references: Vec<String> = references
        .iter()
        .map(|(hash, package)| format!("/nix/store/{hash}-{package}"))
        .collect();
    gradient_db::caches::upstream::VerifiedUpstreamNarInfo {
        hash: hash.to_owned(),
        upstream: never_copy,
        url: format!("https://never-copy.example/nar/{hash}.nar"),
        nar_hash: Some("sha256:nar".to_owned()),
        nar_size: Some(2),
        references: Some(references.join(" ")),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_locally_built_output_held_upstream_completes() {
    let (e1, never_copy) = (
        EvaluationId::now_v7(),
        gradient_entity::ids::CacheUpstreamId::now_v7(),
    );
    let case = Case::start(never_copy_upstream_graph(e1, never_copy)).await;
    let a = case.sb(A).await;
    assert_eq!(
        (a.missing_runtime_deps, a.fetchable),
        (1, false),
        "before: sb(A)"
    );

    let held = gradient_db::caches::upstream::write_never_copy_outputs(
        &case.ctx,
        &[build_verified_upstream_nar_info(never_copy, B_OUT, &[])],
    )
    .await
    .expect("the hold is written");

    assert_eq!(held, vec![B_OUT.to_owned()], "after 1: held hashes");
    let a = case.sb(A).await;
    assert_eq!(
        (a.missing_runtime_deps, a.fetchable),
        (0, true),
        "after 1: the runtime dependent sb(A) sees the held output"
    );
    case.zero_drift("step 1").await;

    case.build_completed(B).await;

    let b = case.sb(B).await;
    assert_eq!((b.status, b.fetchable), (Completed, true), "after 2: sb(B)");
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn never_copy_outputs_that_reference_each_other_complete() {
    let (e1, never_copy) = (
        EvaluationId::now_v7(),
        gradient_entity::ids::CacheUpstreamId::now_v7(),
    );
    let case = Case::start(never_copy_upstream_graph(e1, never_copy)).await;

    let held = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        gradient_db::caches::upstream::write_never_copy_outputs(
            &case.ctx,
            &[
                build_verified_upstream_nar_info(never_copy, B_OUT, &[(C_OUT, "c")]),
                build_verified_upstream_nar_info(never_copy, C_OUT, &[(B_OUT, "b")]),
            ],
        ),
    )
    .await
    .expect("the write ends")
    .expect("the hold is written");

    assert!(held.contains(&B_OUT.to_owned()), "{held:?}");
    for derivation in [A, B, C] {
        assert_eq!(
            case.sb(derivation).await.missing_runtime_deps,
            0,
            "{derivation}"
        );
    }
    case.finish().await;
}

#[tokio::test]
async fn external_never_copy_hold_unblocks_600_parents() {
    let (e1, never_copy) = (
        EvaluationId::now_v7(),
        gradient_entity::ids::CacheUpstreamId::now_v7(),
    );
    let case = Case::start(add_parent_derivations(
        never_copy_upstream_graph(e1, never_copy),
        A,
    ))
    .await;
    assert_eq!(count_queued_parent_builds(&case).await, 0, "before");

    gradient_db::caches::upstream::write_never_copy_outputs(
        &case.ctx,
        &[build_verified_upstream_nar_info(never_copy, B_OUT, &[])],
    )
    .await
    .expect("the hold is written");
    wait_for_unblocked_parents(&case).await;

    assert_eq!(
        count_queued_parent_builds(&case).await,
        TEST_PARENT_DERIVATIONS_WAITING as i64
    );
    assert_eq!(case.sb(A).await.last_unblocked_parent_id, None, "sb(A)");
    case.zero_drift("after the hold").await;
    case.finish().await;
}

#[tokio::test]
async fn push_query_runtime_reference_breaks_fetchability() {
    let (e1, never_copy) = (
        EvaluationId::now_v7(),
        gradient_entity::ids::CacheUpstreamId::now_v7(),
    );
    let case = Case::start(never_copy_upstream_graph(e1, never_copy)).await;

    gradient_db::caches::upstream::write_never_copy_outputs(
        &case.ctx,
        &[build_verified_upstream_nar_info(
            never_copy,
            B_OUT,
            &[(B_OUT, "b"), (C_OUT, "c")],
        )],
    )
    .await
    .expect("the hold is written");
    case.build_completed(B).await;

    let out = case.output_of(B, "out").await;
    assert_eq!(
        (out.nar_hash.as_deref(), out.nar_size),
        (Some("sha256:nar"), Some(2)),
        "after 1: the narinfo of B is recorded"
    );
    assert!(
        case.dependency_link(B, C).await.is_some(),
        "after 1: B runtime-depends on C"
    );
    let (a, b) = (case.sb(A).await, case.sb(B).await);
    assert_eq!(
        (
            b.missing_runtime_deps,
            b.fetchable,
            a.missing_runtime_deps,
            a.fetchable
        ),
        (0, true, 0, true),
        "after 1: sb(B), sb(A)"
    );
    case.zero_drift("step 1").await;

    case.report_missing_nar_of_every_content_variant(C_OUT)
        .await;

    let (a, b) = (case.sb(A).await, case.sb(B).await);
    assert_eq!(
        (b.missing_runtime_deps, b.fetchable),
        (1, false),
        "after 2: sb(B) misses C"
    );
    assert_eq!(
        (a.missing_runtime_deps, a.fetchable),
        (1, false),
        "after 2: sb(A) misses B"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn a_repeated_push_hold_with_a_missing_reference_retracts_fetchability() {
    let (e1, never_copy) = (
        EvaluationId::now_v7(),
        gradient_entity::ids::CacheUpstreamId::now_v7(),
    );
    let case = Case::start(never_copy_upstream_graph(e1, never_copy)).await;
    case.report_missing_nar_of_every_content_variant(C_OUT)
        .await;
    gradient_db::caches::upstream::write_never_copy_outputs(
        &case.ctx,
        &[build_verified_upstream_nar_info(never_copy, B_OUT, &[])],
    )
    .await
    .expect("the hold is written");
    case.build_completed(B).await;

    let (a, b) = (case.sb(A).await, case.sb(B).await);
    assert_eq!(
        (b.fetchable, a.fetchable),
        (true, true),
        "after 1: sb(B), sb(A)"
    );
    case.zero_drift("step 1").await;

    let held = gradient_db::caches::upstream::write_never_copy_outputs(
        &case.ctx,
        &[build_verified_upstream_nar_info(
            never_copy,
            B_OUT,
            &[(C_OUT, "c")],
        )],
    )
    .await
    .expect("the repeated hold is answered");

    assert_eq!(held, vec![B_OUT.to_owned()], "after 2: held hashes");
    let (a, b) = (case.sb(A).await, case.sb(B).await);
    assert_eq!(
        (b.missing_runtime_deps, b.fetchable),
        (1, false),
        "after 2: sb(B) misses C"
    );
    assert_eq!(
        (a.missing_runtime_deps, a.fetchable),
        (1, false),
        "after 2: sb(A) misses B"
    );
    case.zero_drift("step 2").await;
    case.finish().await;
}

#[tokio::test]
async fn a_build_waits_for_its_input_sources_to_be_stored() {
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
            .input_source(&format!("{SOURCE}-src")),
    )
    .await;
    assert_eq!(
        case.status(A).await,
        Created,
        "after 0: sb(A) waits for its source"
    );

    case.commit_nar(nar(SOURCE, "src")).await;
    assert_eq!(case.status(A).await, Queued, "after 1: sb(A)");
    case.zero_drift("step 1").await;
    case.finish().await;
}

async fn record_inline_drv_while_build_waits() -> (Case, Vec<(&'static str, &'static str)>) {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(
        shape()
            .evaluation(e1)
            .derivation(B)
            .inputs_recorded()
            .entry_point("pkg.b")
            .job()
            .probed()
            .drv_cached()
            .output(B_OUT)
            .input_source(A),
    )
    .await;
    assert_eq!(
        case.status(B).await,
        Created,
        "after 0: sb(B) waits for drv(A)"
    );

    let batch_of_a = case
        .tasked(
            e1,
            vec![with_attr(with_output(drv(A, &[]), A_OUT), "pkg.a")],
        )
        .await;
    let metrics = case
        .record_writer_metrics(case.walk(case.with_derivation_texts(e1, batch_of_a).await))
        .await;
    (case, metrics)
}

fn metric_labels(
    metrics: &[(&'static str, &'static str)],
    wanted_metric: &str,
) -> Vec<&'static str> {
    metrics
        .iter()
        .filter(|(metric, _)| *metric == wanted_metric)
        .map(|(_, label)| *label)
        .collect()
}

#[tokio::test]
async fn a_build_waiting_for_a_drv_file_source_is_queued_when_that_drv_file_lands_inline() {
    let (case, metrics) = record_inline_drv_while_build_waits().await;

    assert_eq!(case.status(B).await, Queued, "after 1: sb(B)");
    let savepoints = metric_labels(
        &metrics,
        gradient_util::telemetry::metric::GRAPH_SAVEPOINT_COUNT,
    );
    assert!(
        savepoints.is_empty(),
        "the record transaction queues B without a savepoint: {savepoints:?}"
    );
    case.zero_drift("step 1").await;
    case.finish().await;
}

#[tokio::test]
async fn a_failed_record_step_repeats_the_record_once_with_savepoints() {
    crate::writer::QUEUE_BUILDS_STEP_FAIL_COUNT.set(1);

    let (case, metrics) = record_inline_drv_while_build_waits().await;

    assert_eq!(crate::writer::QUEUE_BUILDS_STEP_FAIL_COUNT.get(), 0);
    assert_eq!(case.status(B).await, Queued, "after 1: sb(B)");
    let record_attempts: Vec<&str> = metric_labels(
        &metrics,
        gradient_util::telemetry::metric::GRAPH_TRANSACTION_ATTEMPTS,
    )
    .into_iter()
    .filter(|label| *label == "record")
    .collect();
    assert_eq!(
        record_attempts.len(),
        2,
        "one attempt without savepoints, one with: {metrics:?}"
    );
    let savepoints = metric_labels(
        &metrics,
        gradient_util::telemetry::metric::GRAPH_SAVEPOINT_COUNT,
    );
    assert_eq!(
        savepoints,
        vec!["queue_builds_for_stored_inputs"],
        "only the repeated record opens a savepoint"
    );
    assert!(
        metric_labels(
            &metrics,
            gradient_util::telemetry::metric::GRAPH_TRANSACTION_RETRIES
        )
        .is_empty(),
        "a failed step is no deadlock retry: {metrics:?}"
    );
    case.zero_drift("the repeated record").await;
    case.finish().await;
}

#[tokio::test]
async fn committing_the_last_output_completes_the_build_and_promotes_its_parents_in_the_same_transaction()
 {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain_with_b_building_open_dispatch_two_outputs(e1)).await;
    case.sql(NOTE_TRANSACTIONS).await;
    case.sql(DERIVATION_BUILD_UPDATE_TRANSACTION_TRIGGER_SQL)
        .await;
    case.commit_nar(commit_of(B_OUT, "b", &[(B_OUT, "b")]))
        .await;
    let dev = gradient_wire::types::BuildOutput {
        name: "dev".into(),
        ..reported_output(B_OUT2, "b-dev")
    };
    case.built_outputs(B, vec![reported_output(B_OUT, "b"), dev], false)
        .await;
    assert_eq!(case.status(B).await, Building, "after the report");
    let before = count_derivation_build_transactions(&case).await;

    case.commit_nar(commit_of(
        B_OUT2,
        "b-dev",
        &[(B_OUT2, "b-dev"), (B_OUT, "b")],
    ))
    .await;

    assert_eq!(case.status(B).await, Completed, "after the last commit");
    assert_eq!(case.status(A).await, Queued, "after the last commit");
    assert_eq!(
        count_derivation_build_transactions(&case).await,
        before + 1,
        "the commit completes B and promotes A in one transaction"
    );
    case.zero_drift("after the last commit").await;
    case.finish().await;
}

#[tokio::test]
async fn w_a_widely_used_dependency_unblocks_its_parents_over_several_writer_turns() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(parents_waiting_on_building_d(e1)).await;
    case.built_outputs(D, vec![reported_output(D_OUT, "d")], false)
        .await;
    assert_eq!(case.status(D).await, Building, "after the report");
    case.ctx.memory.startable_set.take();
    let release = pause_before_commit("unblock_parents");

    let metrics = case
        .record_writer_metrics(async {
            case.commit_nar(commit_of(D_OUT, "d", &[(D_OUT, "d")]))
                .await;
            assert_eq!(case.status(D).await, Completed, "after the commit");
            assert_eq!(
                count_queued_parent_builds(&case).await,
                250,
                "after the commit"
            );
            until_paused().await;
            release.notify_one();
            wait_for_unblocked_parents(&case).await;
        })
        .await;

    assert_eq!(
        count_queued_parent_builds(&case).await,
        TEST_PARENT_DERIVATIONS_WAITING as i64,
        "after the writer is idle"
    );
    assert_eq!(case.sb(D).await.last_unblocked_parent_id, None, "sb(D)");
    let unblock_transactions = metrics
        .iter()
        .filter(|sample| *sample == &(GRAPH_TRANSACTION_MS, "unblock_parents"))
        .count();
    assert_eq!(unblock_transactions, 2, "{metrics:?}");
    assert_eq!(
        case.ctx.memory.startable_set.take().entered,
        parent_derivation_ids(&case).await.into_iter().collect(),
        "every parent entered the startable set"
    );
    case.zero_drift("after the writer is idle").await;
    case.finish().await;
}

#[tokio::test]
async fn m12_a_nar_commit_and_the_output_report_in_one_flush_complete_the_build() {
    let e1 = EvaluationId::now_v7();
    let case = Case::start(chain_with_b_building(e1).open_assignment()).await;
    let commit = store_compressed_nar(&case, e1, commit_of(B_OUT, "b", &[(B_OUT, "b")])).await;
    let report = QueuedBuildOutput {
        shared_build: case.sb(B).await.id,
        dispatched_job: case.open_assignment(B).await.expect("a dispatch").id,
        outputs: vec![reported_output(B_OUT, "b")],
        metrics: None,
        substituted: false,
        used_compile_cache: false,
        other_derivations_on_worker: Vec::new(),
    };

    let (committed, reported) = together(
        case.graph.commit_nar(commit),
        case.graph.queue_build_output(report),
    )
    .await;

    committed.expect("the NAR is committed");
    reported.expect("the build output report is written");
    assert_eq!(case.status(B).await, Completed, "sb(B)");
    assert_eq!(case.status(A).await, Queued, "sb(A)");
    case.zero_drift("after the flush").await;
    case.finish().await;
}

#[tokio::test]
async fn the_substitute_log_of_a_completed_build_goes_only_to_the_commit_that_completed_it() {
    let e1 = EvaluationId::now_v7();
    let case =
        Case::start(chain_with_b_building_open_dispatch_two_outputs(e1).cache_available()).await;
    case.commit_nar(commit_of(B_OUT, "b", &[(B_OUT, "b")]))
        .await;
    let dev = gradient_wire::types::BuildOutput {
        name: "dev".into(),
        ..reported_output(B_OUT2, "b-dev")
    };
    case.built_outputs(B, vec![reported_output(B_OUT, "b"), dev], false)
        .await;
    let unrelated = store_compressed_nar(&case, e1, nar(SOURCE, "source")).await;
    let last_output = store_compressed_nar(
        &case,
        e1,
        commit_of(B_OUT2, "b-dev", &[(B_OUT2, "b-dev"), (B_OUT, "b")]),
    )
    .await;

    let (unrelated, last_output) = together(
        case.graph.commit_nar(unrelated),
        case.graph.commit_nar(last_output),
    )
    .await;

    let unrelated = unrelated.expect("the unrelated NAR is committed");
    let last_output = last_output.expect("the last output NAR is committed");
    assert_eq!(case.status(B).await, Completed, "sb(B)");
    assert_eq!(unrelated.substitute_logs, Vec::new(), "unrelated reply");
    let completed: Vec<_> = last_output
        .substitute_logs
        .iter()
        .map(|log| log.shared_build)
        .collect();
    assert_eq!(completed, vec![case.sb(B).await.id], "last output reply");
    case.finish().await;
}

fn test_output_hash(at: usize) -> String {
    format!("p{at:0>31}")
}

fn shape_with_stored_dependency_and_builders(
    evaluation: EvaluationId,
    cache: gradient_entity::ids::CacheId,
    builders: usize,
) -> Shape {
    let stored_dependency = shape()
        .evaluation(evaluation)
        .into_cache(cache)
        .keyed(Case::key())
        .derivation(B)
        .inputs_recorded()
        .entry_point("pkg.b")
        .job()
        .probed()
        .drv_cached()
        .output(B_OUT)
        .build_status(Completed)
        .cached_output(B);
    (0..builders).fold(stored_dependency, |shape, at| {
        shape
            .derivation(&format!("q{at:0>31}-p{at}.drv"))
            .inputs_recorded()
            .entry_point(&format!("pkg.p{at}"))
            .job()
            .probed()
            .drv_cached()
            .output(&test_output_hash(at))
            .build_status(Building)
            .attempt(AttemptOutcome::Running, None)
    })
}

async fn create_build_output_commits(
    case: &Case,
    evaluation: EvaluationId,
    builders: usize,
) -> Vec<NarCommit> {
    let producer = case
        .make_worker_producer_for_evaluation_project(evaluation)
        .await;
    let mut commits = Vec::with_capacity(builders);
    for at in 0..builders {
        let commit = NarCommit {
            producer: producer.clone(),
            ..commit_of(&test_output_hash(at), &format!("p{at}"), &[(B_OUT, "b")])
        };
        crate::testing::write_commit_compressed_object_to_object_storage(&case.ctx, &commit).await;
        commits.push(commit);
    }
    commits
}

async fn start_fake_s3_head_response(
    response: wiremock::ResponseTemplate,
) -> (wiremock::MockServer, gradient_storage::NarStore) {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("HEAD"))
        .respond_with(response)
        .mount(&server)
        .await;
    let store = gradient_storage::NarStore::s3(
        "bucket",
        "us-east-1",
        Some(&server.uri()),
        Some("key"),
        Some("secret"),
        "",
        false,
        gradient_storage::S3Timeouts::default(),
    )
    .expect("the S3 store opens");
    (server, store)
}

async fn commit_uploaded_nar(
    case: &Case,
    nar_storage: gradient_storage::NarStore,
    commit: NarCommit,
) -> anyhow::Result<NarCommitted> {
    let mut ctx = case.ctx.clone();
    ctx.storage.nar_storage = nar_storage;
    let (reply, answer) = tokio::sync::oneshot::channel();
    let queued = vec![(commit, reply.into())];
    let left = crate::writer::commit_queued_nar_uploads(&ctx, None, queued).await;
    assert_eq!(left.len(), 0);
    answer.await.expect("a reply")
}

async fn count_cached_output_rows(case: &Case) -> (usize, usize) {
    let hash = test_output_hash(0);
    let records = format!("SELECT id::text FROM cached_path WHERE hash = '{hash}'");
    let signatures = format!(
        "SELECT s.id::text FROM cached_path_signature s \
         JOIN cached_path p ON p.id = s.cached_path WHERE p.hash = '{hash}'"
    );
    (
        case.db.texts(&records).await.len(),
        case.db.texts(&signatures).await.len(),
    )
}

#[tokio::test]
async fn missing_or_error_object_writes_nothing() {
    let e1 = EvaluationId::now_v7();
    let cache = gradient_entity::ids::CacheId::now_v7();
    let case = Case::start(shape_with_stored_dependency_and_builders(e1, cache, 1)).await;
    let commits = create_build_output_commits(&case, e1, 1).await;
    for (status, expected) in [
        (404, "didn't exist in storage"),
        (403, "The storage gave no answer"),
    ] {
        let response = wiremock::ResponseTemplate::new(status);
        let (_server, storage) = start_fake_s3_head_response(response).await;
        let refused = commit_uploaded_nar(&case, storage, commits[0].clone())
            .await
            .expect_err("storage did not confirm the object");
        assert!(refused.to_string().contains(expected), "{refused:#}");
        assert_eq!(count_cached_output_rows(&case).await, (0, 0));
    }
    case.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_existence_check_releases_locks_and_connection_until_answer() {
    let e1 = EvaluationId::now_v7();
    let cache = gradient_entity::ids::CacheId::now_v7();
    let case = Case::start(shape_with_stored_dependency_and_builders(e1, cache, 1)).await;
    let commits = create_build_output_commits(&case, e1, 1).await;
    let storage_delay = Duration::from_secs(4);
    let response = wiremock::ResponseTemplate::new(200)
        .insert_header("ETag", "\"1\"")
        .insert_header("Content-Length", "1")
        .insert_header("Last-Modified", "Thu, 01 Jan 2026 00:00:00 GMT")
        .set_delay(storage_delay);
    let (server, storage) = start_fake_s3_head_response(response).await;

    let start = std::time::Instant::now();
    let commit = commit_uploaded_nar(&case, storage, commits[0].clone());
    let other_work_on_the_database = async {
        while server.received_requests().await.unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(storage_delay / 2).await;
        let open_transactions = "SELECT pid::text FROM pg_stat_activity \
             WHERE datname = current_database() AND xact_start IS NOT NULL \
             AND pid <> pg_backend_pid()";
        assert_eq!(case.db.texts(open_transactions).await.len(), 0);
        case.db
            .execute(
                "DO $$ BEGIN LOCK TABLE cached_path, derivation_build \
                 IN ACCESS EXCLUSIVE MODE NOWAIT; END $$",
            )
            .await;
        assert_eq!(count_cached_output_rows(&case).await, (0, 0));
        assert!(start.elapsed() < storage_delay, "storage still hangs");
    };
    let (committed, ()) = tokio::join!(commit, other_work_on_the_database);

    committed.expect("the late answer confirms the object");
    assert_eq!(count_cached_output_rows(&case).await, (1, 1));
    case.finish().await;
}

#[tokio::test]
async fn a_repeated_path_and_the_commits_behind_it_wait_for_the_next_batch() {
    let e1 = EvaluationId::now_v7();
    let cache = gradient_entity::ids::CacheId::now_v7();
    let case = Case::start(shape_with_stored_dependency_and_builders(e1, cache, 3)).await;
    let commits = create_build_output_commits(&case, e1, 3).await;
    let queued = [0, 1, 0, 2].map(|at| commits[at].clone());
    let (replies, answers): (Vec<_>, Vec<_>) = queued
        .iter()
        .map(|_| tokio::sync::oneshot::channel())
        .unzip();
    let queued = queued
        .into_iter()
        .zip(replies.into_iter().map(Into::into))
        .collect();

    let next = crate::writer::commit_queued_nar_uploads(&case.ctx, None, queued).await;
    let next_paths: Vec<_> = next.iter().map(|(commit, _)| &commit.store_path).collect();
    assert_eq!(next_paths, [&commits[0].store_path, &commits[2].store_path]);

    let left = crate::writer::commit_queued_nar_uploads(&case.ctx, None, next).await;
    assert_eq!(left.len(), 0);
    for answer in answers {
        answer
            .await
            .expect("a reply")
            .expect("the NAR is committed");
    }
    case.finish().await;
}

async fn count_batch_commit_statements(case: &Case, commits: &[NarCommit]) -> usize {
    let statements = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut counted = case.db.connection();
    let counter = std::sync::Arc::clone(&statements);
    counted.set_metric_callback(move |_| {
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
    let ctx = gradient_db::DbContext {
        worker_db: gradient_db::WorkerDb::new(counted),
        ..case.ctx.clone()
    };
    let keys = &crate::nar::find_object_keys_in_storage_at_batch_start(&ctx, commits).await;
    let before = statements.load(std::sync::atomic::Ordering::Relaxed);
    crate::writer::transact(
        &ctx,
        crate::writer::DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS,
        move |scoped| async move { crate::nar::commit_batch(&scoped, commits, keys).await },
    )
    .await
    .expect("the NAR batch is committed");
    statements.load(std::sync::atomic::Ordering::Relaxed) - before
}

async fn read_commit_cache_rows(case: &Case) -> Vec<String> {
    let mut rows = case
        .db
        .texts(
            "SELECT 'cached_path ' || (to_jsonb(cp) - 'id' - 'created_at')::text \
             FROM cached_path cp ORDER BY cp.hash",
        )
        .await;
    rows.extend(
        case.db
            .texts(
                "SELECT 'producer ' || cp.hash || ' ' || (p.worker_registration IS NOT NULL) || ' ' \
                 || (to_jsonb(p) - 'id' - 'created_at' - 'cached_path' - 'worker_registration')::text \
                 FROM store_path_content_producer p \
                 JOIN cached_path cp ON cp.id = p.cached_path \
                 ORDER BY 1",
            )
            .await,
    );
    rows.extend(
        case.db
            .texts(
                "SELECT 'signature ' || cp.hash || ' ' || (s.signature IS NOT NULL) || ' ' \
                 || (to_jsonb(s) - 'id' - 'created_at' - 'cached_path' - 'signature')::text \
                 FROM cached_path_signature s JOIN cached_path cp ON cp.id = s.cached_path \
                 ORDER BY 1",
            )
            .await,
    );
    rows
}

#[tokio::test]
async fn m_sixty_four_nar_commits_run_as_many_statements_as_two() {
    let cache = gradient_entity::ids::CacheId::now_v7();
    let mut statements = Vec::new();
    let mut batch_rows = Vec::new();
    for builders in [2, 64] {
        let evaluation = EvaluationId::now_v7();
        let case = Case::start(shape_with_stored_dependency_and_builders(
            evaluation, cache, builders,
        ))
        .await;
        let commits = create_build_output_commits(&case, evaluation, builders).await;
        statements.push(count_batch_commit_statements(&case, &commits).await);
        batch_rows = read_commit_cache_rows(&case).await;
        case.zero_drift("the batch commit").await;
        case.finish().await;
    }

    let evaluation = EvaluationId::now_v7();
    let single = Case::start(shape_with_stored_dependency_and_builders(
        evaluation, cache, 64,
    ))
    .await;
    for commit in create_build_output_commits(&single, evaluation, 64).await {
        let commit = &commit;
        single
            .run_in_transaction_with_limits(
                crate::writer::DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS,
                move |scoped| async move {
                    commit_through(CommitFunction::Single, &scoped, commit).await
                },
            )
            .await
            .expect("the single NAR is committed");
    }
    let single_rows = read_commit_cache_rows(&single).await;
    single.zero_drift("the single commits").await;
    single.finish().await;

    assert_eq!(batch_rows.len(), single_rows.len(), "row count");
    assert_eq!(
        batch_rows, single_rows,
        "rows of one batch and of single commits"
    );
    assert_eq!(
        statements[0], statements[1],
        "statements of a batch of 2 and of 64 NAR commits"
    );
}

async fn batch_commit_statement_texts(case: &Case, commits: &[NarCommit]) -> Vec<String> {
    let statements = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut recorded = case.db.connection();
    let log = std::sync::Arc::clone(&statements);
    recorded.set_metric_callback(move |info| {
        log.lock().unwrap().push(info.statement.sql.clone());
    });
    let ctx = gradient_db::DbContext {
        worker_db: gradient_db::WorkerDb::new(recorded),
        ..case.ctx.clone()
    };
    let keys = &crate::nar::find_object_keys_in_storage_at_batch_start(&ctx, commits).await;
    statements.lock().unwrap().clear();
    crate::writer::transact(
        &ctx,
        crate::writer::DEFAULT_GRAPH_WRITER_MESSAGE_TRANSACTION_LIMITS,
        move |scoped| async move { crate::nar::commit_batch(&scoped, commits, keys).await },
    )
    .await
    .expect("the NAR batch is committed");
    std::mem::take(&mut *statements.lock().unwrap())
}

#[tokio::test]
async fn m_a_nar_commit_with_references_walks_no_need_when_its_producer_has_no_open_dependency() {
    let evaluation = EvaluationId::now_v7();
    let cache = gradient_entity::ids::CacheId::now_v7();
    let case = Case::start(shape_with_stored_dependency_and_builders(
        evaluation, cache, 8,
    ))
    .await;
    let commits = create_build_output_commits(&case, evaluation, 8).await;

    let statements = batch_commit_statement_texts(&case, &commits).await;

    assert!(
        !statements
            .iter()
            .any(|sql| sql.contains("WITH RECURSIVE region")),
        "a NAR commit whose producer has no open dependency walks no need"
    );
    let stored = case.sb(B).await;
    assert_eq!(
        (stored.wanted, stored.status, stored.fetchable),
        (false, Completed, true),
        "sb(B)"
    );
    for at in 0..8 {
        let builder = case.sb(&format!("q{at:0>31}-p{at}.drv")).await;
        assert_eq!(
            (builder.wanted, builder.status, builder.fetchable),
            (true, Building, false),
            "sb(p{at})"
        );
    }
    case.zero_drift("the batch commit").await;
    case.finish().await;
}

#[tokio::test(start_paused = true)]
async fn at_most_sixty_four_storage_checks_of_one_batch_run_at_the_same_time() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (running, most_running) = (&AtomicUsize::new(0), &AtomicUsize::new(0));

    let found = crate::nar::find_existing_keys(
        (0..200).map(|index| index.to_string()).collect(),
        |key| async move {
            most_running.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            running.fetch_sub(1, Ordering::SeqCst);
            let found = if key.ends_with('7') {
                Err(anyhow::anyhow!("the storage is not reachable"))
            } else {
                Ok(!key.ends_with('3'))
            };
            (key, found)
        },
    )
    .await;

    assert_eq!(most_running.load(Ordering::SeqCst), 64);
    let expected: std::collections::HashSet<String> = (0..200)
        .map(|index| index.to_string())
        .filter(|key| !key.ends_with(['3', '7']))
        .collect();
    assert_eq!(found.existing_keys, expected);
    assert_eq!(found.unknown_existence_keys.len(), 20);
    assert!(
        found
            .unknown_existence_keys
            .iter()
            .all(|key| key.ends_with('7'))
    );
}

async fn check_storage_with_silent_keys(silent: usize, delay: Duration) {
    let start = tokio::time::Instant::now();

    let found = crate::nar::find_existing_keys(
        (0..200).map(|index| index.to_string()).collect(),
        |key| async move {
            if key.parse::<usize>().expect("index") < silent {
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(delay).await;
            (key, Ok(true))
        },
    )
    .await;

    let waited = start.elapsed();
    let timeout = gradient_db::caches::demotion::OBJECT_EXISTS_RESPONSE_TIMEOUT;
    assert!(
        waited < timeout + Duration::from_secs(1),
        "200 checks waited {waited:?}"
    );
    let (unknown, existing) = (0..200)
        .map(|index| index.to_string())
        .partition(|key| key.parse::<usize>().expect("index") < silent);
    assert_eq!(found.unknown_existence_keys, unknown);
    assert_eq!(found.existing_keys, existing);
}

#[tokio::test(start_paused = true)]
async fn sixty_four_silent_storage_checks_do_not_hide_present_files() {
    check_storage_with_silent_keys(64, Duration::ZERO).await;
}

#[tokio::test(start_paused = true)]
async fn slow_storage_answers_do_not_extend_the_wait_of_the_batch() {
    check_storage_with_silent_keys(63, Duration::from_secs(20)).await;
}

#[tokio::test(start_paused = true)]
async fn storage_that_never_answers_leaves_every_file_unknown_after_one_timeout() {
    check_storage_with_silent_keys(200, Duration::ZERO).await;
}

#[tokio::test]
async fn commit_reports_unanswered_storage_check_apart_from_missing_file() {
    let evaluation = EvaluationId::now_v7();
    let case = Case::start(chain(evaluation)).await;
    let producer = case
        .make_worker_producer_for_evaluation_project(evaluation)
        .await;
    let commit = NarCommit {
        producer,
        ..commit_of(B_OUT, "b", &[(B_OUT, "b")])
    };
    let missing = crate::nar::find_object_keys_in_storage_at_batch_start(
        &case.ctx,
        std::slice::from_ref(&commit),
    )
    .await;
    let NarCommitContent::ServerComputedNarAndCompressedFileHashesAndSizes(facts) = &commit.content
    else {
        panic!("the server computed the facts of the upload");
    };
    let unknown = crate::nar::UploadKeyExistence {
        unknown_existence_keys: [
            facts.object_storage_key_for_store_path_hash_and_compressed_file_sha256(B_OUT)
        ]
        .into(),
        ..Default::default()
    };

    for (existence, expected) in [
        (&missing, "didn't exist in storage"),
        (&unknown, "The storage gave no answer"),
    ] {
        let transaction = std::sync::Arc::new(
            case.ctx
                .worker_db
                .begin()
                .await
                .expect("a transaction opens"),
        );
        let scoped = case.ctx.in_transaction(std::sync::Arc::clone(&transaction));
        let refused = crate::nar::commit(&scoped, &commit, existence)
            .await
            .expect_err("the file is not known to exist");
        assert!(refused.to_string().contains(expected), "{refused:#}");
    }
    case.finish().await;
}
