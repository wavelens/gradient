/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;
use std::time::Duration;

use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::ids::{CacheId, EvaluationId};
use gradient_fixtures::shape::{Shape, shape};
use gradient_wire::types::{BuildProduct, WorkerBuildInput};

use super::two_writers::{pause_before_commit, until_paused, until_sessions_wait_on_lock};
use super::{
    A, A_OUT, B, B_OUT, C, C_OUT, Case, D, D_OUT, NOTE_TRANSACTIONS, P, P_OUT, commit_of,
    reported_output, store_path, transactions_writing, with_verified_content_from_nar_bytes,
};
use crate::finished_builds::{TRANSACTION_KIND, save_build_batch};
use crate::messages::{
    BuildSaveResult, FinishedBuildSave, NarCommitContent, QueuedBuildOutput, Transition,
};
use crate::record_writer::PendingWork;
use crate::testing::write_commit_compressed_object_to_object_storage;

struct TestStep {
    derivation: &'static str,
    output: &'static str,
    name: &'static str,
    status: BuildStatus,
}

const STEP_C: TestStep = TestStep {
    derivation: C,
    output: C_OUT,
    name: "c",
    status: BuildStatus::Queued,
};
const STEP_B: TestStep = TestStep {
    derivation: B,
    output: B_OUT,
    name: "b",
    status: BuildStatus::Created,
};
const STEP_A: TestStep = TestStep {
    derivation: A,
    output: A_OUT,
    name: "a",
    status: BuildStatus::Created,
};

fn with_step(shape: Shape, step: &TestStep, inputs: &[&TestStep]) -> Shape {
    let shape = shape
        .derivation(step.derivation)
        .inputs_recorded()
        .entry_point(&format!("pkg.{}", step.name))
        .job()
        .probed()
        .drv_cached()
        .output(step.output)
        .build_status(step.status);
    inputs
        .iter()
        .fold(shape, |shape, input| shape.depends_on(input.derivation))
}

fn chain_of_three(evaluation: EvaluationId) -> Shape {
    let shape = shape()
        .evaluation(evaluation)
        .evaluation_status(EvaluationStatus::Building)
        .into_cache(CacheId::now_v7())
        .keyed(Case::key());
    let shape = with_step(shape, &STEP_C, &[]);
    let shape = with_step(shape, &STEP_B, &[&STEP_C]);
    with_step(shape, &STEP_A, &[&STEP_B])
}

fn nar_hash(build: &FinishedBuildSave) -> String {
    let NarCommitContent::ServerComputedNarAndCompressedFileHashesAndSizes(facts) =
        &build.nars[0].content
    else {
        unreachable!("the test commits carry verified content")
    };
    facts.nar_hash().to_owned()
}

async fn finished(
    case: &Case,
    step: &TestStep,
    inputs: &[(&TestStep, &FinishedBuildSave)],
) -> FinishedBuildSave {
    let evaluation = case.first_evaluation_id().await;
    let references: Vec<_> = inputs
        .iter()
        .map(|(input, _)| (input.output, input.name))
        .collect();
    let nar = case
        .replace_nar_commit_placeholder_producer_with_first_project_worker_producer(
            with_verified_content_from_nar_bytes(
                commit_of(step.output, step.name, &references),
                step.name.as_bytes(),
            ),
        )
        .await;
    write_commit_compressed_object_to_object_storage(&case.ctx, &nar).await;
    let claim = case
        .make_build_claim(evaluation, step.derivation, None)
        .await;
    FinishedBuildSave {
        derivation: case.db.id_of(step.derivation).await,
        pending_inputs: inputs.iter().map(|(_, build)| build.derivation).collect(),
        worker_id: "worker".into(),
        connection: case.db.ensure_open_worker_connection_id("worker").await,
        output: QueuedBuildOutput {
            shared_build: claim.derivation_build,
            dispatched_job: claim.dispatch_row.id,
            outputs: vec![reported_output(step.output, step.name)],
            metrics: None,
            substituted: false,
            used_compile_cache: false,
            other_derivations_on_worker: Vec::new(),
        },
        claim,
        nars: vec![nar],
        inputs: inputs
            .iter()
            .map(|(input, build)| WorkerBuildInput {
                store_path: store_path(input.output, input.name),
                nar_hash: nar_hash(build),
            })
            .collect(),
        received_at: gradient_types::now(),
    }
}

async fn finished_chain(case: &Case) -> Vec<FinishedBuildSave> {
    let c = finished(case, &STEP_C, &[]).await;
    let b = finished(case, &STEP_B, &[(&STEP_C, &c)]).await;
    let a = finished(case, &STEP_A, &[(&STEP_B, &b)]).await;
    vec![c, b, a]
}

async fn save(case: &Case, builds: Vec<FinishedBuildSave>) -> Vec<BuildSaveResult> {
    case.graph
        .commit_builds(builds)
        .await
        .expect("the graph writer answers")
}

async fn assert_saved(case: &Case, step: &TestStep) {
    let name = step.name;
    assert_eq!(
        case.status(step.derivation).await,
        BuildStatus::Completed,
        "{name}"
    );
    assert!(
        case.sb(step.derivation).await.fetchable,
        "{name} is fetchable"
    );
    assert!(
        case.db
            .signatures(step.output)
            .await
            .iter()
            .any(|row| row.signature.is_some()),
        "{name} is signed"
    );
    assert!(
        case.open_assignment(step.derivation).await.is_none(),
        "{name} holds no open assignment"
    );
}

async fn assert_not_saved(case: &Case, step: &TestStep, status: BuildStatus) {
    let name = step.name;
    assert_eq!(case.status(step.derivation).await, status, "{name}");
    assert!(
        case.find_cached_path(step.output).await.is_none(),
        "{name} has no record"
    );
    assert!(
        case.db.signatures(step.output).await.is_empty(),
        "{name} has no signature"
    );
    assert!(
        case.attempts(step.derivation).await.is_empty(),
        "{name} has no attempt"
    );
    assert!(
        case.open_assignment(step.derivation).await.is_none(),
        "{name} holds no open assignment"
    );
}

fn distinct(transactions: Vec<String>) -> usize {
    transactions.into_iter().collect::<BTreeSet<_>>().len()
}

#[tokio::test]
async fn a_finished_chain_is_saved_in_one_transaction() {
    let case = Case::start(chain_of_three(EvaluationId::now_v7())).await;
    case.sql(NOTE_TRANSACTIONS).await;
    let chain = finished_chain(&case).await;

    let results = save(&case, chain).await;

    assert!(
        results
            .iter()
            .all(|result| matches!(result, BuildSaveResult::Saved(build) if build.nars.len() == 1)),
        "{results:?}"
    );
    for step in [&STEP_C, &STEP_B, &STEP_A] {
        assert_saved(&case, step).await;
    }
    let stored = transactions_writing(&case, "cached_path").await;
    let claimed = transactions_writing(&case, "dispatched_job").await;
    assert_eq!((stored.len(), claimed.len()), (3, 3));
    assert_eq!(distinct([stored, claimed].concat()), 1);
    case.finish().await;
}

#[tokio::test]
async fn nothing_of_a_finished_chain_is_visible_before_the_commit() {
    let case = Case::start(chain_of_three(EvaluationId::now_v7())).await;
    let chain = finished_chain(&case).await;
    let release = pause_before_commit(TRANSACTION_KIND);

    let check = async {
        until_paused().await;
        assert_not_saved(&case, &STEP_C, BuildStatus::Queued).await;
        assert_not_saved(&case, &STEP_B, BuildStatus::Created).await;
        assert_not_saved(&case, &STEP_A, BuildStatus::Created).await;
        release.notify_one();
    };
    let (results, ()) = tokio::join!(save(&case, chain), check);

    assert!(
        results
            .iter()
            .all(|result| matches!(result, BuildSaveResult::Saved(_))),
        "{results:?}"
    );
    assert_saved(&case, &STEP_A).await;
    case.finish().await;
}

async fn middle_step_with_wrong_inputs(inputs: impl FnOnce(&mut Vec<WorkerBuildInput>)) {
    let case = Case::start(chain_of_three(EvaluationId::now_v7())).await;
    let mut chain = finished_chain(&case).await;
    inputs(&mut chain[1].inputs);

    let results = save(&case, chain).await;

    assert!(
        matches!(
            results.as_slice(),
            [
                BuildSaveResult::Saved(_),
                BuildSaveResult::InputsDiffer,
                BuildSaveResult::InputNotSaved
            ]
        ),
        "{results:?}"
    );
    assert_saved(&case, &STEP_C).await;
    assert_not_saved(&case, &STEP_B, BuildStatus::Queued).await;
    assert_not_saved(&case, &STEP_A, BuildStatus::Created).await;
    case.finish().await;
}

#[tokio::test]
async fn a_step_built_with_other_input_content_is_not_saved() {
    middle_step_with_wrong_inputs(|inputs| {
        inputs[0].nar_hash = gradient_storage::compress_nar_bytes_and_verify_stream(b"other")
            .nar_hash()
            .to_owned();
    })
    .await;
}

#[tokio::test]
async fn a_step_built_with_an_input_without_record_is_not_saved() {
    middle_step_with_wrong_inputs(|inputs| {
        inputs.push(WorkerBuildInput {
            store_path: store_path(D_OUT, "d"),
            nar_hash: inputs[0].nar_hash.clone(),
        });
    })
    .await;
}

#[tokio::test]
async fn a_finished_chain_of_an_aborted_evaluation_is_not_saved() {
    let evaluation = EvaluationId::now_v7();
    let case = Case::start(chain_of_three(evaluation)).await;
    let chain = finished_chain(&case).await;
    case.set_evaluation_status(evaluation, EvaluationStatus::Aborted)
        .await;
    case.transition(Transition::AbortEvaluationSharedBuilds {
        evaluation,
        hard: true,
    })
    .await;

    let results = save(&case, chain).await;

    assert!(
        matches!(
            results.as_slice(),
            [
                BuildSaveResult::ClaimRejected | BuildSaveResult::BuildAborted,
                BuildSaveResult::ClaimRejected
                    | BuildSaveResult::BuildAborted
                    | BuildSaveResult::InputNotSaved,
                BuildSaveResult::ClaimRejected
                    | BuildSaveResult::BuildAborted
                    | BuildSaveResult::InputNotSaved,
            ]
        ),
        "{results:?}"
    );
    for step in [&STEP_C, &STEP_B, &STEP_A] {
        assert_not_saved(&case, step, BuildStatus::Aborted).await;
    }
    case.finish().await;
}

#[tokio::test]
async fn a_step_with_an_invalid_report_keeps_the_steps_before_it() {
    let case = Case::start(chain_of_three(EvaluationId::now_v7())).await;
    let mut chain = finished_chain(&case).await;
    chain[1].output.outputs[0].products = vec![BuildProduct {
        file_type: "file".into(),
        subtype: "doc".into(),
        name: "bad\0name".into(),
        path: format!("/nix/store/{B_OUT}-b/file"),
        size: Some(1),
    }];

    let results = save(&case, chain).await;

    assert!(
        matches!(
            results.as_slice(),
            [
                BuildSaveResult::Saved(_),
                BuildSaveResult::Failed(_),
                BuildSaveResult::InputNotSaved
            ]
        ),
        "{results:?}"
    );
    assert_saved(&case, &STEP_C).await;
    assert_not_saved(&case, &STEP_B, BuildStatus::Queued).await;
    assert_not_saved(&case, &STEP_A, BuildStatus::Created).await;
    case.finish().await;
}

#[tokio::test]
async fn three_finished_builds_without_evaluation_records_report_first_waiting_others_input_not_saved()
 {
    let case = Case::start(chain_of_three(EvaluationId::now_v7())).await;
    let chain = finished_chain(&case).await;
    let pending_records = PendingWork::default();
    pending_records.add_queued_message(&[C_OUT, B_OUT, A_OUT].map(str::to_owned));

    let results = save_build_batch(&case.ctx, None, &pending_records, &chain).await;

    assert!(
        matches!(
            results.as_slice(),
            [
                BuildSaveResult::EvaluationRecordsPending,
                BuildSaveResult::InputNotSaved,
                BuildSaveResult::InputNotSaved
            ]
        ),
        "{results:?}"
    );
    case.finish().await;
}

#[tokio::test]
async fn a_step_without_its_stored_object_is_not_saved() {
    let case = Case::start(chain_of_three(EvaluationId::now_v7())).await;
    let chain = finished_chain(&case).await;
    let NarCommitContent::ServerComputedNarAndCompressedFileHashesAndSizes(facts) =
        &chain[1].nars[0].content
    else {
        unreachable!()
    };
    let key = facts.object_storage_key_for_store_path_hash_and_compressed_file_sha256(B_OUT);
    case.ctx
        .storage
        .nar_storage
        .delete(&key)
        .await
        .expect("the object is removed");

    let results = save(&case, chain).await;

    assert!(
        matches!(
            results.as_slice(),
            [
                BuildSaveResult::Saved(_),
                BuildSaveResult::Failed(_),
                BuildSaveResult::InputNotSaved
            ]
        ),
        "{results:?}"
    );
    assert_not_saved(&case, &STEP_B, BuildStatus::Queued).await;
    case.finish().await;
}

async fn first_transaction_fails_with(code: &str) {
    let case = Case::start(chain_of_three(EvaluationId::now_v7())).await;
    case.sql(NOTE_TRANSACTIONS).await;
    case.sql(&format!(
        "CREATE SEQUENCE failures; \
         CREATE FUNCTION fail_once() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN \
             IF nextval('failures') = 1 THEN \
                 RAISE EXCEPTION 'first transaction' USING ERRCODE = '{code}'; \
             END IF; \
             RETURN NULL; \
         END $$; \
         CREATE TRIGGER fail_first AFTER INSERT ON cached_path \
             FOR EACH STATEMENT EXECUTE FUNCTION fail_once();"
    ))
    .await;
    let chain = finished_chain(&case).await;

    let results = save(&case, chain).await;

    assert!(
        results
            .iter()
            .all(|result| matches!(result, BuildSaveResult::Saved(_))),
        "{results:?}"
    );
    let stored = transactions_writing(&case, "cached_path").await;
    assert_eq!((stored.len(), distinct(stored)), (3, 1), "{code}");
    case.finish().await;
}

#[tokio::test]
async fn a_deadlocked_save_repeats_the_whole_transaction() {
    first_transaction_fails_with("40P01").await;
}

#[tokio::test]
async fn a_save_with_a_serialization_failure_repeats_the_whole_transaction() {
    first_transaction_fails_with("40001").await;
}

const STEP_D: TestStep = TestStep {
    derivation: D,
    output: D_OUT,
    name: "d",
    status: BuildStatus::Created,
};
const STEP_P: TestStep = TestStep {
    derivation: P,
    output: P_OUT,
    name: "p",
    status: BuildStatus::Created,
};

fn two_chains_between_shared_steps(evaluation: EvaluationId) -> Shape {
    let shape = shape()
        .evaluation(evaluation)
        .evaluation_status(EvaluationStatus::Building)
        .into_cache(CacheId::now_v7())
        .keyed(Case::key());
    let shape = with_step(shape, &STEP_C, &[]);
    let shape = with_step(shape, &STEP_B, &[&STEP_C]);
    let shape = with_step(shape, &STEP_A, &[&STEP_B, &STEP_C]);
    let shape = with_step(shape, &STEP_D, &[&STEP_C]);
    with_step(shape, &STEP_P, &[&STEP_A, &STEP_D])
}

#[tokio::test]
async fn two_servers_save_chains_with_shared_steps() {
    let case = Case::start(two_chains_between_shared_steps(EvaluationId::now_v7())).await;
    let c = finished(&case, &STEP_C, &[]).await;
    let b = finished(&case, &STEP_B, &[(&STEP_C, &c)]).await;
    let a = finished(&case, &STEP_A, &[(&STEP_B, &b), (&STEP_C, &c)]).await;
    let d = finished(&case, &STEP_D, &[(&STEP_C, &c)]).await;
    let c_again = finished(&case, &STEP_C, &[]).await;
    let other_server = case.ctx.clone();
    let release = pause_before_commit(TRANSACTION_KIND);

    let first = save(&case, vec![c, b, a]);
    let second = async {
        until_paused().await;
        let chain = [c_again, d.clone()];
        let pending_records = PendingWork::default();
        let save = save_build_batch(&other_server, None, &pending_records, &chain);
        let commit_first = async {
            assert_eq!(until_sessions_wait_on_lock(&case, 1).await, 1);
            release.notify_one();
        };
        tokio::join!(save, commit_first).0
    };
    let (first, second) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(first, second)
    })
    .await
    .expect("both servers answer");

    assert!(
        first
            .iter()
            .all(|result| matches!(result, BuildSaveResult::Saved(_))),
        "{first:?}"
    );
    assert!(
        matches!(
            second.as_slice(),
            [
                BuildSaveResult::ClaimRejected,
                BuildSaveResult::InputNotSaved
            ]
        ),
        "{second:?}"
    );
    assert!(matches!(
        save(&case, vec![d]).await.as_slice(),
        [BuildSaveResult::Saved(_)]
    ));
    let parent = case.sb(P).await;
    assert_eq!(
        (parent.blocking_deps, parent.status),
        (0, BuildStatus::Queued)
    );
    case.finish().await;
}

#[tokio::test]
async fn two_servers_saving_inputs_of_the_same_step_at_once_let_it_start() {
    for _ in 0..5 {
        let case = Case::start(two_chains_between_shared_steps(EvaluationId::now_v7())).await;
        let c = finished(&case, &STEP_C, &[]).await;
        save(&case, vec![c.clone()]).await;
        let b = finished(&case, &STEP_B, &[(&STEP_C, &c)]).await;
        let a = finished(&case, &STEP_A, &[(&STEP_B, &b), (&STEP_C, &c)]).await;
        let d = finished(&case, &STEP_D, &[(&STEP_C, &c)]).await;
        let other_server = case.ctx.clone();
        let (pending_records, other_chain) = (PendingWork::default(), [d]);

        let (first, second) = tokio::join!(
            save(&case, vec![b, a]),
            save_build_batch(&other_server, None, &pending_records, &other_chain)
        );

        assert!(
            first
                .iter()
                .chain(&second)
                .all(|result| matches!(result, BuildSaveResult::Saved(_))),
            "{first:?} {second:?}"
        );
        let parent = case.sb(P).await;
        assert_eq!(
            (parent.blocking_deps, parent.status),
            (0, BuildStatus::Queued)
        );
        case.finish().await;
    }
}
