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
use gradient_entity::ids::{DispatchedJobId, EvaluationId};
use gradient_graph::{NarCommit, NarCommitContent, Transition};
use gradient_wire::types::WorkerBuildInput;

use super::dependency_chains::{
    CHAIN, assert_not_started, commit_and_complete, insert_derivation_chain, report_output,
    start_case_with_four_builds_ahead, wait_until_assigned, waits,
};
use super::{
    A, A_OUT, B, C, C_OUT, D, N, P, SchedulerCase, build_output, output_nar, with_references,
};
use crate::actor::{INPUT_CONTENT_CHANGED_REASON, INPUTS_NOT_SENT_REASON, SchedulerMsg};
use crate::early_build_result::{EarlyBuildResult, UnrecordedOutput, WorkerBuildReport};

const W1: &str = "w1";

struct ChainWithFinishedSteps {
    chain: Vec<(&'static str, &'static str)>,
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

fn chain_of_42_derivations() -> Vec<(&'static str, &'static str)> {
    let further = (CHAIN.len()..42).map(|step| {
        let path: &'static str = format!("{step:032}-step{step}.drv").leak();
        let out: &'static str = format!("{:032}", 100 + step).leak();
        (path, out)
    });
    CHAIN.into_iter().chain(further).collect()
}

impl ChainWithFinishedSteps {
    async fn start() -> Self {
        Self::start_chain(CHAIN.to_vec()).await
    }

    async fn start_chain(chain: Vec<(&'static str, &'static str)>) -> Self {
        let shape = insert_derivation_chain(EvaluationId::now_v7(), &chain);
        let (case, first) = start_case_with_four_builds_ahead(shape, 1).await;
        let mut started = Self {
            chain,
            case,
            first,
            assignments: HashMap::new(),
        };
        started.record_sent_build_assignments().await;
        started
    }

    async fn record_sent_build_assignments(&mut self) {
        for sent in self.case.process_queued_dispatch(W1).await {
            for (path, _) in &self.chain {
                if self.case.key(path).await == sent.job_id() {
                    self.assignments.insert(path, sent.assignment_id());
                }
            }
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
        let (path, out) = self.chain[step];
        let (input, input_out) = self.chain[step - 1];
        let case = &self.case;
        let key = case.key(path).await;
        let assignment = self.assignments[path];
        case.scheduler
            .build_ended_before_commit(W1, &key, assignment, true)
            .await;
        let input_path = output_nar(input, input_out).store_path;
        let (_, input_name) = input_path.split_once('-').expect("a store path");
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
            let (path, out) = self.chain[*step];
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
            let (path, out) = self.chain[*step];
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

#[tokio::test]
async fn worker_gets_no_builds_at_unsaved_limit() {
    let mut chain = ChainWithFinishedSteps::start_chain(chain_of_42_derivations()).await;
    let mut next = 1;
    while chain.assignments.contains_key(chain.chain[next].0) {
        let (input, input_out) = chain.chain[next - 1];
        chain
            .finish_step(next, vec![used_input(input_out, input)])
            .await;
        chain.case.settled().await;
        chain.record_sent_build_assignments().await;
        next += 1;
    }
    let finished: Vec<usize> = (1..next).collect();
    assert!((32..36).contains(&finished.len()), "{}", finished.len());
    chain.assert_unrecorded(&finished).await;
    let (path, out) = chain.chain[next];
    assert_not_started(&chain.case, &[path]).await;

    chain.save_first().await;

    chain.assert_saved(&finished).await;
    let case = &chain.case;
    assert_eq!(case.dispatched_jobs_of(path).await.len(), 1);
    case.report_building(W1, &case.key(path).await).await;
    report_output(case, W1, path, out).await;
    wait_until_assigned(case, W1, chain.chain[next + 4].0).await;
    case.check("after the chain continues").await;
    chain.case.finish().await;
}
