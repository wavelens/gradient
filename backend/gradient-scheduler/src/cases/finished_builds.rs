/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::Arc;

use gradient_entity::build::BuildStatus;
use gradient_entity::dispatched_job::DispatchedJobOutcome;
use gradient_entity::evaluation;
use gradient_entity::ids::DispatchedJobId;
use gradient_graph::{NarCommit, NarCommitContent, Transition};
use gradient_wire::types::WorkerBuildInput;

use super::dependency_chains::{
    CHAIN, assert_not_started, chain_with_four_builds_assigned_in_advance, commit_and_complete,
    waits,
};
use super::{
    A, A_OUT, B, C, C_OUT, D, N, P, SchedulerCase, build_output, output_nar, with_references,
};
use crate::actor::{INPUT_CONTENT_CHANGED_REASON, INPUTS_NOT_SENT_REASON, SchedulerMsg};
use crate::early_build_result::{EarlyBuildResult, UnrecordedOutput, WorkerBuildReport};

const W1: &str = "w1";

struct ChainWithFinishedSteps {
    case: SchedulerCase,
    first: DispatchedJobId,
    assignments: HashMap<&'static str, DispatchedJobId>,
}

fn verified_output(commit: NarCommit) -> UnrecordedOutput {
    let NarCommitContent::ServerComputedNarAndCompressedFileHashesAndSizes(verified) =
        commit.content
    else {
        unreachable!("the test outputs carry verified content")
    };
    UnrecordedOutput {
        store_path: commit.store_path,
        verified,
        references: commit.references,
        deriver: commit.deriver,
        ca: commit.ca,
    }
}

fn used_input(out: &str, package: &str) -> WorkerBuildInput {
    let output = verified_output(output_nar(package, out));
    WorkerBuildInput {
        store_path: output.store_path,
        nar_hash: output.verified.nar_hash().to_owned(),
    }
}

impl ChainWithFinishedSteps {
    async fn start() -> Self {
        let (case, first) = chain_with_four_builds_assigned_in_advance(1).await;
        let mut assignments = HashMap::new();
        for sent in case.process_queued_dispatch(W1).await {
            for (path, _) in CHAIN {
                if case.key(path).await == sent.job_id() {
                    assignments.insert(path, sent.assignment_id());
                }
            }
        }
        Self {
            case,
            first,
            assignments,
        }
    }

    async fn with_finished(steps: &[usize]) -> Self {
        let chain = Self::start().await;
        for step in steps {
            let (input, input_out) = CHAIN[step - 1];
            chain
                .finish_step(*step, vec![used_input(input_out, input)])
                .await;
        }
        chain
    }

    async fn finish_step(
        &self,
        step: usize,
        inputs: Vec<WorkerBuildInput>,
    ) -> Arc<EarlyBuildResult> {
        let (path, out) = CHAIN[step];
        let (_, input_out) = CHAIN[step - 1];
        let case = &self.case;
        let key = case.key(path).await;
        let assignment = self.assignments[path];
        case.scheduler
            .build_ended_before_commit(W1, &key, assignment, true)
            .await;
        let input_name = ["a", "b", "c", "d", "n", "p"][step - 1];
        let nar = with_references(output_nar(path, out), &[(input_out, input_name)]);
        gradient_graph::testing::write_commit_compressed_object_to_object_storage(&case.ctx, &nar)
            .await;
        let result = Arc::new(EarlyBuildResult::default());
        result.add_outputs([verified_output(nar)]);
        assert!(result.add_report(WorkerBuildReport {
            outputs: vec![build_output(path, out)],
            metrics: None,
            inputs,
            received_at: gradient_types::now(),
        }));
        case.scheduler
            .outputs_saved_before_inputs(W1, &key, assignment, result.clone())
            .await;
        result
    }

    async fn save_first(&self) {
        commit_and_complete(&self.case, W1, CHAIN[0], self.first).await;
        self.case.settled().await;
        self.case.admit_startable_moves().await;
        self.case.process_queued_dispatch(W1).await;
    }

    async fn assert_saved(&self, steps: &[usize]) {
        for step in steps {
            let (path, out) = CHAIN[*step];
            let build = self.case.sb(path).await;
            assert_eq!(build.status, BuildStatus::Completed, "{path}");
            assert!(build.ready_at.is_some(), "{path}");
            let [job] = self.case.dispatched_jobs_of(path).await.try_into().unwrap();
            assert_eq!(job.id, self.assignments[path]);
            assert_eq!(job.outcome, Some(DispatchedJobOutcome::Completed));
            let record = self.case.cached_path(out).await.expect("the output record");
            assert!(record.file_hash.is_some(), "{path}");
            assert_eq!(waits(&self.case, W1, path).await, None, "{path}");
        }
    }

    async fn assert_unrecorded(&self, steps: &[usize]) {
        for step in steps {
            let (path, out) = CHAIN[*step];
            assert!(self.case.cached_path(out).await.is_none(), "{path}");
            assert_ne!(self.case.sb(path).await.status, BuildStatus::Completed);
        }
    }
}

#[tokio::test]
async fn finished_steps_are_saved_together_with_their_input() {
    let chain = ChainWithFinishedSteps::with_finished(&[1, 2, 3]).await;
    chain.assert_unrecorded(&[1, 2, 3]).await;
    assert_eq!(chain.case.dispatched_jobs_of(B).await, vec![]);

    chain.save_first().await;

    chain.assert_saved(&[1, 2, 3]).await;
    let (b, c, d) = (
        chain.case.key(B).await,
        chain.case.key(C).await,
        chain.case.key(D).await,
    );
    assert_eq!(chain.case.take_saved_early_builds(W1), [b, c, d]);
    assert_eq!(
        waits(&chain.case, W1, N).await,
        Some(false),
        "N still builds and is claimed right away"
    );
    assert_eq!(chain.case.dispatched_jobs_of(N).await.len(), 1);
    assert!(waits(&chain.case, W1, P).await.is_some());
    chain.case.check("after the save").await;
    chain.case.finish().await;
}

#[tokio::test]
async fn a_step_that_finishes_before_its_turn_waits_for_the_running_step() {
    let chain = ChainWithFinishedSteps::with_finished(&[1, 3]).await;

    chain.save_first().await;

    chain.assert_saved(&[1]).await;
    chain.assert_unrecorded(&[2, 3]).await;
    assert_eq!(chain.case.dispatched_jobs_of(C).await.len(), 1);
    assert_eq!(chain.case.dispatched_jobs_of(D).await, vec![]);
    assert_eq!(waits(&chain.case, W1, D).await, Some(true));
    chain.case.check("after the save").await;
    chain.case.finish().await;
}

#[tokio::test]
async fn an_input_saved_with_other_content_refuses_the_step_and_every_later_one() {
    let chain = ChainWithFinishedSteps::with_finished(&[1, 2, 3]).await;
    let case = &chain.case;
    let other_content = NarCommit {
        content: NarCommitContent::ServerComputedNarAndCompressedFileHashesAndSizes(
            gradient_storage::compress_nar_bytes_and_verify_stream(b"content of another worker"),
        ),
        ..output_nar(A, A_OUT)
    };

    case.commit_nar(other_content).await;
    case.admit_startable_moves().await;
    case.settled().await;

    chain.assert_unrecorded(&[1, 2, 3]).await;
    let reasons = case.withdrawn_waiting_jobs(W1).await;
    assert!(
        reasons.contains(&(case.key(B).await, INPUT_CONTENT_CHANGED_REASON.to_owned())),
        "{reasons:?}"
    );
    let build = case.sb(B).await;
    assert_eq!((build.status, build.attempt), (BuildStatus::Queued, 0));
    assert_not_started(case, &[C, D, N, P]).await;
    case.check("after the refused step").await;
    chain.case.finish().await;
}

#[tokio::test]
async fn a_report_without_exactly_the_sent_inputs_refuses_the_step() {
    let other = used_input(C_OUT, C);
    for inputs in [
        vec![],
        vec![used_input(A_OUT, A), other.clone()],
        vec![other],
    ] {
        let chain = ChainWithFinishedSteps::start().await;
        chain.finish_step(1, inputs).await;

        let reasons = chain.case.withdrawn_waiting_jobs(W1).await;
        let refused = (chain.case.key(B).await, INPUTS_NOT_SENT_REASON.to_owned());
        assert!(reasons.contains(&refused), "{reasons:?}");
        chain.save_first().await;

        chain.assert_unrecorded(&[1]).await;
        chain.case.check("after the refused step").await;
        chain.case.finish().await;
    }
}

#[tokio::test]
async fn an_aborted_step_is_not_saved_with_its_input() {
    let chain = ChainWithFinishedSteps::with_finished(&[1, 2]).await;
    let case = &chain.case;
    let evaluation = case.db.rows::<evaluation::Entity>().await[0].id;
    for path in [B, C, D, N, P] {
        case.transition(Transition::AbortBuild {
            evaluation,
            shared_build: case.sb(path).await.id,
        })
        .await;
    }

    chain.save_first().await;

    chain.assert_unrecorded(&[1, 2]).await;
    assert_eq!(case.sb(B).await.status, BuildStatus::Aborted);
    crate::loops::withdraw_early_assignments(&case.scheduler)
        .await
        .expect("the check of the waiting builds succeeds");
    assert_eq!(waits(case, W1, B).await, None);
    assert_eq!(case.dispatched_jobs_of(B).await, vec![]);
    chain.case.finish().await;
}

#[tokio::test]
async fn results_of_a_lost_connection_are_dropped_and_their_steps_build_again() {
    let chain = ChainWithFinishedSteps::start().await;
    let result = chain.finish_step(1, vec![used_input(A_OUT, A)]).await;
    let case = &chain.case;

    case.disconnect(W1).await;
    case.settled().await;

    assert_eq!(Arc::strong_count(&result), 1, "the scheduler holds nothing");
    assert!(!result.is_saved_with_build());
    case.commit_nar(output_nar(A, A_OUT)).await;
    case.admit_startable_moves().await;
    chain.assert_unrecorded(&[1]).await;
    assert_not_started(case, &[B, C, D, N, P]).await;
    chain.case.finish().await;
}

#[tokio::test]
async fn finished_build_is_saved_again_after_lost_reply() {
    let chain = ChainWithFinishedSteps::with_finished(&[1, 2]).await;
    let case = &chain.case;
    let job_ids = vec![case.key(B).await];

    let lost = case
        .scheduler
        .call(|reply| SchedulerMsg::StartLoadedWaitingJobs { job_ids, reply })
        .await
        .expect("the scheduler answers");
    assert_eq!(lost.finished[0].builds.len(), 2);
    assert_eq!(lost.saving.len(), 1);
    drop(lost);
    chain.save_first().await;

    chain.assert_saved(&[1, 2]).await;
    case.check("after the second save").await;
    chain.case.finish().await;
}

#[tokio::test]
async fn a_result_of_a_replaced_assignment_is_ignored() {
    let chain = ChainWithFinishedSteps::start().await;
    let case = &chain.case;
    let key = case.key(B).await;
    let result = Arc::new(EarlyBuildResult::default());

    case.scheduler
        .outputs_saved_before_inputs(W1, &key, DispatchedJobId::now_v7(), result.clone())
        .await;
    case.scheduler.counts().await.expect("the scheduler counts");

    assert_eq!(Arc::strong_count(&result), 1);
    assert_eq!(waits(case, W1, B).await, Some(false), "B still builds");
    chain.save_first().await;
    assert_eq!(case.sb(B).await.status, BuildStatus::Building);
    chain.assert_unrecorded(&[1]).await;
    chain.case.finish().await;
}
