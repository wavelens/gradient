/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use gradient_entity::build::BuildStatus;
use gradient_graph::GcRequest;
use gradient_storage::NarStore;
use gradient_storage::log_chunk::read_chunks;
use gradient_wire::types::{BuildSpec, BuildStage, WorkerBuildInput};
use gradient_worker_client::testing::{Assignment, ProtoPeer};

use super::super::server::build_worker_id;
use super::super::workers::{
    build_output_from_derivation_output, compress_outputs_for_upload, output_path_nar,
    send_worker_metrics,
};
use super::*;

const CHAIN_LENGTH: usize = 3;

type RejectedPaths = Vec<(String, String)>;

#[derive(Clone, Copy, PartialEq)]
enum SecondWorkerServer {
    Same,
    RestartedBeforeSecondWorker,
    SecondWorkerSameDatabase,
}

#[derive(Clone, Copy, PartialEq)]
enum EarlyReport {
    Missing,
    WithUsedInputs,
}

struct WorkerChainWithEarlyUploads {
    setup: CrashRecoveryTestSetup,
    worker: Option<ProtoPeer>,
    builds: Vec<Assignment>,
    uploads: JoinSet<anyhow::Result<RejectedPaths>>,
}

fn build_of(assignment: &Assignment) -> &BuildSpec {
    assignment.job.build_spec().expect("a build job")
}

fn output_path(assignment: &Assignment) -> &str {
    &build_of(assignment).outputs[0].path
}

fn output_hash(assignment: &Assignment) -> &str {
    let name = output_path(assignment).trim_start_matches("/nix/store/");
    name.split_once('-').unwrap().0
}

async fn connect_test_build_worker(
    setup: &CrashRecoveryTestSetup,
    server: &RunningServer,
    worker_index: usize,
    running: &[&Assignment],
) -> ProtoPeer {
    let capabilities = GradientCapabilities {
        build: true,
        ..Default::default()
    };
    let spec = worker_connection_settings(
        setup.test.project,
        build_worker_id(worker_index),
        capabilities,
    );
    let worker = ProtoPeer::connect(&server.proto_url, spec).await.unwrap();
    let running_jobs = ClientMessage::RunningJobs {
        assignments: running
            .iter()
            .map(|assignment| RunningAssignment {
                assignment_id: assignment.assignment_id.clone(),
                kind: JobKind::Build,
            })
            .collect(),
    };
    worker.send(running_jobs).await.unwrap();
    send_worker_metrics(&worker, 0.0).await.unwrap();
    let limit = ClientMessage::JobLimit {
        kind: JobKind::Build,
        limit: 1,
    };
    worker.send(limit).await.unwrap();
    worker
}

fn assigned_job(message: ServerMessage) -> Option<(Assignment, bool)> {
    let ServerMessage::AssignJob {
        job_id,
        assignment_id,
        job,
        uncommitted_input_paths,
        ..
    } = message
    else {
        return None;
    };
    let assignment = Assignment {
        job_id,
        assignment_id,
        job,
    };
    Some((assignment, !uncommitted_input_paths.is_empty()))
}

async fn accept(worker: &ProtoPeer, assignment: &Assignment) {
    let accepted = ClientMessage::AssignJobResponse {
        job_id: assignment.job_id.clone(),
        accepted: true,
        reason: None,
        endpoint: None,
        job_limit_exceeded: false,
    };
    worker.send(accepted).await.unwrap();
}

async fn accept_next_job_with_unstored_inputs(worker: &mut ProtoPeer) -> (Assignment, bool) {
    let (assignment, unstored_inputs) = worker.recv_until(assigned_job).await.unwrap();
    accept(worker, &assignment).await;
    (assignment, unstored_inputs)
}

async fn send_update(worker: &ProtoPeer, assignment: &Assignment, update: JobUpdateKind) {
    let update = ClientMessage::JobUpdate {
        job_id: assignment.job_id.clone(),
        assignment_id: assignment.assignment_id.clone(),
        update,
        update_number: 0,
    };
    worker.send(update).await.unwrap();
}

async fn send_finished_build_reports(worker: &ProtoPeer, assignment: &Assignment) {
    let build = build_of(assignment);
    let building = JobUpdateKind::Building {
        build_id: build.build_id.clone(),
    };
    send_update(worker, assignment, building).await;
    let outputs = JobUpdateKind::BuildOutput {
        build_id: build.build_id.clone(),
        outputs: build
            .outputs
            .iter()
            .map(build_output_from_derivation_output)
            .collect(),
        metrics: None,
        substituted: false,
        used_compile_cache: false,
    };
    send_update(worker, assignment, outputs).await;
    send_update(worker, assignment, JobUpdateKind::Stage(BuildStage::Upload)).await;
}

fn used_output(store_path: &str) -> WorkerBuildInput {
    let nar = output_path_nar(store_path).unwrap();
    let verified = gradient_storage::compress_nar_bytes_and_verify_stream(&nar);
    WorkerBuildInput {
        store_path: store_path.to_owned(),
        nar_hash: verified.nar_hash().to_owned(),
    }
}

fn committed_inputs(message: ServerMessage) -> Option<(String, Vec<WorkerBuildInput>)> {
    let ServerMessage::InputsCommitted { job_id, paths } = message else {
        return None;
    };
    let inputs = paths.into_iter().map(|entry| WorkerBuildInput {
        store_path: entry.path,
        nar_hash: entry.nar_hash.expect("the hash of the saved input"),
    });
    Some((job_id, inputs.collect()))
}

async fn send_early_report(worker: &ProtoPeer, input: &Assignment, assignment: &Assignment) {
    let outputs = build_of(assignment).outputs.iter();
    let inputs = build_of(input).outputs.iter();
    let report = JobUpdateKind::EarlyBuildOutput {
        outputs: outputs.map(build_output_from_derivation_output).collect(),
        metrics: None,
        inputs: inputs.map(|output| used_output(&output.path)).collect(),
    };
    send_update(worker, assignment, report).await;
}

async fn send_log(worker: &ProtoPeer, assignment: &Assignment, text: &str) {
    let chunk = ClientMessage::LogChunk {
        job_id: assignment.job_id.clone(),
        data: text.to_owned().into_bytes().into(),
    };
    worker.send(chunk).await.unwrap();
}

async fn wait_until_job_aborted(worker: &mut ProtoPeer, assignment: &Assignment) {
    worker
        .recv_until(|message| match message {
            ServerMessage::AbortJob { job_id, .. } if job_id == assignment.job_id => Some(()),
            _ => None,
        })
        .await
        .unwrap();
}

async fn upload_and_complete(worker: &ProtoPeer, assignment: &Assignment) {
    let nars = compress_outputs_for_upload(build_of(assignment), output_path_nar)
        .await
        .unwrap();
    let rejected = worker
        .upload_outputs(assignment, false, nars)
        .await
        .unwrap();
    assert!(rejected.is_empty(), "{rejected:?}");
    worker.complete(assignment).await.unwrap();
}

impl WorkerChainWithEarlyUploads {
    async fn start(report: EarlyReport) -> Self {
        let setup = CrashRecoveryTestSetup::with_claimed_evaluation().await;
        setup.send_updates(evaluation_status_updates()).await;
        setup
            .send_updates(setup.results(0..setup.derivations.len()))
            .await;
        setup.send_final_report(JobOutcome::Completed).await;
        tokio::time::timeout(DEADLINE, setup.test.wait_until_evaluation_job_ends())
            .await
            .expect("the evaluation job ends");

        let mut worker = connect_test_build_worker(&setup, &setup.server, 0, &[]).await;
        let (first, unstored_inputs) = accept_next_job_with_unstored_inputs(&mut worker).await;
        assert!(!unstored_inputs);
        send_finished_build_reports(&worker, &first).await;
        let mut builds = vec![first];
        let mut early_outputs = Vec::new();
        while builds.len() < CHAIN_LENGTH {
            let (next, unstored_inputs) = accept_next_job_with_unstored_inputs(&mut worker).await;
            assert!(unstored_inputs);
            let nars = compress_outputs_for_upload(build_of(&next), output_path_nar)
                .await
                .unwrap();
            match report {
                EarlyReport::Missing => {
                    send_update(&worker, &next, JobUpdateKind::Stage(BuildStage::Upload)).await;
                }
                EarlyReport::WithUsedInputs => {
                    send_early_report(&worker, &builds[builds.len() - 1], &next).await;
                }
            }
            builds.push(next.clone());
            early_outputs.push((next, nars));
        }
        let mut uploads = JoinSet::new();
        for (assignment, nars) in early_outputs {
            uploads.spawn(worker.upload_outputs(&assignment, true, nars));
        }
        let chain = Self {
            setup,
            worker: Some(worker),
            builds,
            uploads,
        };
        chain.wait_until_counts([(0, 0), (0, 1), (0, 1)]).await;
        chain
    }

    async fn save_reported_builds(&mut self) -> ProtoPeer {
        let mut worker = self.worker.take().unwrap();
        upload_and_complete(&worker, &self.builds[0]).await;
        self.wait_until_counts([(1, 1), (1, 1), (1, 1)]).await;
        assert_eq!(self.rejected_early_uploads().await, 0);
        for steps in self.builds.windows(2) {
            let (job_id, paths) = worker.recv_until(committed_inputs).await.unwrap();
            assert_eq!(job_id, steps[1].job_id);
            assert_eq!(paths, [used_output(output_path(&steps[0]))]);
        }
        worker
    }

    async fn stored_log(&self, assignment: &Assignment) -> Option<String> {
        let dispatch = &assignment.assignment_id;
        let attempt =
            format!("SELECT id::text FROM build_attempt WHERE dispatched_job = '{dispatch}'");
        let attempts = self.setup.test.db.texts(&attempt).await;
        let [attempt] = attempts.as_slice() else {
            panic!("{attempts:?} instead of one build attempt");
        };
        let chunks =
            format!("SELECT id::text FROM build_log_chunk WHERE build_attempt = '{attempt}'");
        let chunk_count = self.setup.test.db.texts(&chunks).await.len();
        let chunk_count = u32::try_from(chunk_count).unwrap();
        let storage = self.setup.test.log_storage.as_ref();
        let log = read_chunks(storage, attempt.parse().unwrap(), chunk_count);
        (chunk_count > 0).then_some(log.await.unwrap())
    }

    async fn wait_until_log_stored(&self, assignment: &Assignment, expected: &str) {
        let mut log = None;
        let wait = async {
            while log.as_deref() != Some(expected) {
                tokio::time::sleep(Duration::from_millis(20)).await;
                log = self.stored_log(assignment).await;
            }
        };
        let stored = tokio::time::timeout(DEADLINE, wait).await;
        assert!(stored.is_ok(), "{log:?} instead of {expected:?}");
    }

    async fn path_row_and_object_counts(&self, hash: &str) -> (usize, usize) {
        let rows = format!("SELECT id::text FROM cached_path WHERE hash = '{hash}'");
        (
            self.setup.test.db.texts(&rows).await.len(),
            self.stored_object_keys(hash).await.len(),
        )
    }

    async fn stored_object_keys(&self, hash: &str) -> Vec<String> {
        let storage = NarStore::local(self.setup.test.nar_upload_dir.path()).unwrap();
        let objects = storage.list_shard(&hash[..2]).await.unwrap();
        let keys = objects.into_iter().map(|(key, _)| key);
        keys.filter(|key| key.starts_with(hash)).collect()
    }

    async fn wait_for_dependency_failed_build(&self, assignment: &Assignment) {
        let (_, build) = assignment.job_id.split_once(':').unwrap();
        let skipped = format!(
            "SELECT id::text FROM derivation_build WHERE id = '{build}' AND status = {}",
            BuildStatus::DependencyFailed as i32
        );
        let wait = async {
            while self.setup.test.db.texts(&skipped).await.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(DEADLINE, wait)
            .await
            .expect("the failure reaches the build");
    }

    async fn clean_orphan_objects(&self) {
        let mut object_storage_keys = Vec::new();
        for build in &self.builds {
            object_storage_keys.extend(self.stored_object_keys(output_hash(build)).await);
        }
        let orphans = GcRequest::OrphanObjects {
            object_storage_keys,
        };
        let graph = &self.setup.server.scheduler.graph;
        graph.gc(orphans).await.unwrap();
    }

    async fn wait_until_counts(&self, expected: [(usize, usize); CHAIN_LENGTH]) {
        let mut counts = Vec::new();
        let wait = async {
            while counts != expected {
                tokio::time::sleep(Duration::from_millis(20)).await;
                counts.clear();
                for build in &self.builds {
                    counts.push(self.path_row_and_object_counts(output_hash(build)).await);
                }
            }
        };
        let reached = tokio::time::timeout(DEADLINE, wait).await;
        assert!(reached.is_ok(), "{counts:?} instead of {expected:?}");
    }

    async fn rejected_early_uploads(&mut self) -> usize {
        let mut rejected = 0;
        let uploads = async {
            while let Some(upload) = self.uploads.join_next().await {
                rejected += upload.unwrap().unwrap().len();
            }
        };
        tokio::time::timeout(DEADLINE, uploads)
            .await
            .expect("the server answers the early uploads");
        rejected
    }

    async fn second_worker_builds(&self, server: &RunningServer) {
        let mut worker = connect_test_build_worker(&self.setup, server, 0, &[]).await;
        let mut waiting: HashMap<String, Assignment> = HashMap::new();
        let mut built = Vec::new();
        while built.len() < CHAIN_LENGTH {
            let (build, unstored_inputs) = worker
                .recv_until(|message| match message {
                    ServerMessage::InputsCommitted { job_id, .. } => {
                        waiting.remove(&job_id).map(|build| (build, None))
                    }
                    message => {
                        assigned_job(message).map(|(build, unstored)| (build, Some(unstored)))
                    }
                })
                .await
                .unwrap();
            if unstored_inputs.is_some() {
                accept(&worker, &build).await;
            }
            if unstored_inputs == Some(true) {
                waiting.insert(build.job_id.clone(), build);
                continue;
            }
            send_finished_build_reports(&worker, &build).await;
            upload_and_complete(&worker, &build).await;
            built.push(output_path(&build).to_owned());
        }
        let expected: Vec<_> = self.builds.iter().map(output_path).collect();
        assert_eq!(built, expected);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_build_in_the_middle_of_a_chain_removes_the_finished_uploads_after_it() {
    let mut chain = WorkerChainWithEarlyUploads::start(EarlyReport::Missing).await;

    let mut worker = chain.worker.take().unwrap();
    upload_and_complete(&worker, &chain.builds[0]).await;
    worker
        .recv_until(|message| match message {
            ServerMessage::InputsCommitted { job_id, .. } => {
                (job_id == chain.builds[1].job_id).then_some(())
            }
            _ => None,
        })
        .await
        .unwrap();
    chain.wait_until_counts([(1, 1), (0, 1), (0, 1)]).await;
    worker
        .fail(&chain.builds[1], BuildFailureKind::Permanent)
        .await
        .unwrap();

    assert_eq!(chain.rejected_early_uploads().await, 2);
    chain
        .wait_for_dependency_failed_build(&chain.builds[2])
        .await;
    chain.clean_orphan_objects().await;
    chain.wait_until_counts([(1, 1), (0, 0), (0, 0)]).await;
    drop(worker);
    chain.setup.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reported_early_builds_are_saved_as_soon_as_their_input_is_saved() {
    let mut chain = WorkerChainWithEarlyUploads::start(EarlyReport::WithUsedInputs).await;

    let worker = chain.save_reported_builds().await;

    for build in &chain.builds[1..] {
        worker.complete(build).await.unwrap();
    }
    drop(worker);
    chain.setup.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn builds_saved_with_input_are_logged_and_readable_after_completion() {
    let mut chain = WorkerChainWithEarlyUploads::start(EarlyReport::WithUsedInputs).await;
    let worker = chain.save_reported_builds().await;

    for build in &chain.builds[1..] {
        send_log(&worker, build, output_path(build)).await;
        worker.complete(build).await.unwrap();
    }

    for build in &chain.builds[1..] {
        chain.wait_until_log_stored(build, output_path(build)).await;
    }
    drop(worker);
    chain.setup.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn saved_build_log_can_be_resent_only_by_same_worker_after_disconnect() {
    let mut chain = WorkerChainWithEarlyUploads::start(EarlyReport::WithUsedInputs).await;
    drop(chain.save_reported_builds().await);
    let (setup, build) = (&chain.setup, &chain.builds[1]);

    let mut other = connect_test_build_worker(setup, &setup.server, 1, &[build]).await;
    wait_until_job_aborted(&mut other, build).await;
    send_log(&other, build, "log of another worker").await;
    let worker = connect_test_build_worker(setup, &setup.server, 0, &[build]).await;
    send_log(&worker, build, "log of the build").await;
    worker.complete(build).await.unwrap();
    chain.wait_until_log_stored(build, "log of the build").await;
    setup
        .wait_until_final_report_saved(&build.assignment_id)
        .await;
    drop(worker);

    let mut worker = connect_test_build_worker(setup, &setup.server, 0, &[build]).await;
    wait_until_job_aborted(&mut worker, build).await;
    drop((other, worker));
    chain.setup.finish().await;
}

async fn check_early_uploads_are_rebuilt_on(server: SecondWorkerServer) {
    for report in [EarlyReport::Missing, EarlyReport::WithUsedInputs] {
        check_reported_early_uploads_are_rebuilt_on(server, report).await;
    }
}

async fn check_reported_early_uploads_are_rebuilt_on(
    server: SecondWorkerServer,
    report: EarlyReport,
) {
    let mut chain = WorkerChainWithEarlyUploads::start(report).await;
    let second_server = match server {
        SecondWorkerServer::SecondWorkerSameDatabase => Some(chain.setup.test.start_server().await),
        _ => None,
    };

    chain.uploads.shutdown().await;
    if server == SecondWorkerServer::RestartedBeforeSecondWorker {
        chain.setup.crash_and_restart_server().await;
        chain.setup.reconnect().await;
    }
    chain.worker = None;
    chain.wait_until_counts([(0, 0), (0, 1), (0, 1)]).await;
    let server = second_server.as_ref().unwrap_or(&chain.setup.server);
    chain.second_worker_builds(server).await;

    chain.wait_until_counts([(1, 1), (1, 1), (1, 1)]).await;
    if let Some(server) = second_server {
        assert!(server.shutdown.cancel_and_drain(DEADLINE).await);
        drop(server.runtime);
    }
    chain.setup.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn early_uploads_of_a_lost_connection_are_never_recorded() {
    check_early_uploads_are_rebuilt_on(SecondWorkerServer::Same).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn early_uploads_before_a_server_crash_are_never_recorded() {
    check_early_uploads_are_rebuilt_on(SecondWorkerServer::RestartedBeforeSecondWorker).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn early_uploads_survive_cleanup_on_another_server() {
    check_early_uploads_are_rebuilt_on(SecondWorkerServer::SecondWorkerSameDatabase).await;
}
