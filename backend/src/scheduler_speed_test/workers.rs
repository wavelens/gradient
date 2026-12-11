/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Instant;

use anyhow::Context;
use gradient_wire::messages::{ClientMessage, GradientCapabilities, ServerMessage};
use gradient_wire::types::{BuildOutput, BuildSpec, Job, JobKind, JobUpdateKind, UploadedNar};
use gradient_worker_client::nar::{NarSource, read_compress_nar};
use gradient_worker_client::testing::{Assignment, ProtoPeer};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

use super::server::{SpeedTestServer, build_worker_id};

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct WorkerFrameCounts {
    pub to_server: u64,
    pub from_server: u64,
}

#[derive(Default)]
struct JobTimestamps {
    first_assignment: OnceLock<Instant>,
    completions: Mutex<Vec<Instant>>,
}

type JobWakeSenders = HashMap<String, oneshot::Sender<()>>;

pub(crate) struct SimulatedBuildWorkers {
    worker_connections: Vec<Arc<ProtoPeer>>,
    timestamps: Arc<JobTimestamps>,
    message_loops: JoinSet<()>,
}

impl SimulatedBuildWorkers {
    pub async fn connect(
        server: &SpeedTestServer,
        workers: usize,
        slots: u32,
        nars: Arc<HashMap<String, Vec<u8>>>,
    ) -> anyhow::Result<Self> {
        let timestamps = Arc::new(JobTimestamps::default());
        let mut worker_connections = Vec::with_capacity(workers);
        let mut message_loops = JoinSet::new();
        for index in 0..workers {
            let id = build_worker_id(index);
            let capabilities = GradientCapabilities {
                build: true,
                ..Default::default()
            };
            let spec = server.worker_connection_settings(id.clone(), capabilities, slots);
            let mut peer = ProtoPeer::connect(&server.proto_url, spec).await?;
            anyhow::ensure!(
                !peer.handshake.authorized_peers.is_empty(),
                "the server authorized no project for the worker {id}"
            );
            let messages = peer.take_message_receiver();
            let peer = Arc::new(peer);
            peer.send(ClientMessage::JobLimit {
                kind: JobKind::Build,
                limit: slots,
            })
            .await?;
            message_loops.spawn(run_worker_message_loop(
                Arc::clone(&peer),
                messages,
                Arc::clone(&nars),
                Arc::clone(&timestamps),
            ));
            worker_connections.push(peer);
        }
        Ok(Self {
            worker_connections,
            timestamps,
            message_loops,
        })
    }

    pub fn completion_times(&self) -> Vec<Instant> {
        self.timestamps
            .completions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn first_assignment(&self) -> Option<Instant> {
        self.timestamps.first_assignment.get().copied()
    }

    pub async fn stop(mut self) -> WorkerFrameCounts {
        self.message_loops.shutdown().await;
        self.worker_connections
            .iter()
            .map(|peer| peer.sent_and_received_frame_counts())
            .fold(WorkerFrameCounts::default(), |total, (sent, received)| {
                WorkerFrameCounts {
                    to_server: total.to_server + sent,
                    from_server: total.from_server + received,
                }
            })
    }
}

async fn run_worker_message_loop(
    peer: Arc<ProtoPeer>,
    mut messages: mpsc::UnboundedReceiver<ServerMessage>,
    nars: Arc<HashMap<String, Vec<u8>>>,
    timestamps: Arc<JobTimestamps>,
) {
    let mut job_wake_senders_by_id = JobWakeSenders::new();
    let mut jobs = JoinSet::new();
    while let Some(message) = messages.recv().await {
        match message {
            ServerMessage::AssignJob {
                job_id,
                assignment_id,
                job,
                uncommitted_input_paths,
                ..
            } => {
                timestamps.first_assignment.get_or_init(Instant::now);
                let inputs_committed_rx = (!uncommitted_input_paths.is_empty()).then(|| {
                    let (wake, woken) = oneshot::channel();
                    job_wake_senders_by_id.insert(job_id.clone(), wake);
                    woken
                });
                let assignment = Assignment {
                    job_id,
                    assignment_id,
                    job,
                };
                let (peer, nars, timestamps) = (
                    Arc::clone(&peer),
                    Arc::clone(&nars),
                    Arc::clone(&timestamps),
                );
                jobs.spawn(async move {
                    let job_id = assignment.job_id.clone();
                    if let Err(error) =
                        run_build_job(&peer, assignment, inputs_committed_rx, &nars, &timestamps)
                            .await
                    {
                        panic!("the simulated build job {job_id} failed: {error:#}");
                    }
                });
            }
            ServerMessage::InputsCommitted { job_id, .. } => {
                if let Some(wake) = job_wake_senders_by_id.remove(&job_id) {
                    let _ = wake.send(());
                }
            }
            _ => {}
        }
        while jobs.try_join_next().is_some() {}
    }
}

async fn run_build_job(
    peer: &ProtoPeer,
    assignment: Assignment,
    inputs_committed_rx: Option<oneshot::Receiver<()>>,
    nars: &HashMap<String, Vec<u8>>,
    timestamps: &JobTimestamps,
) -> anyhow::Result<()> {
    let Job::Build(job) = &assignment.job else {
        anyhow::bail!(
            "the server assigned a job that is not a build: {:?}",
            assignment.job
        );
    };
    let build = &job.build;
    peer.send(ClientMessage::AssignJobResponse {
        job_id: assignment.job_id.clone(),
        accepted: true,
        reason: None,
        endpoint: None,
        job_limit_exceeded: false,
    })
    .await?;
    if let Some(woken) = inputs_committed_rx {
        woken.await?;
    }
    let update = |update| ClientMessage::JobUpdate {
        job_id: assignment.job_id.clone(),
        assignment_id: assignment.assignment_id.clone(),
        update,
    };
    peer.send(update(JobUpdateKind::Building {
        build_id: build.build_id.clone(),
    }))
    .await?;
    peer.send(update(JobUpdateKind::BuildOutput {
        build_id: build.build_id.clone(),
        outputs: build
            .outputs
            .iter()
            .map(build_output_from_derivation_output)
            .collect(),
        metrics: None,
        substituted: false,
    }))
    .await?;
    let rejected = peer
        .upload_outputs(
            &assignment.job_id,
            compress_outputs_for_upload(build, nars).await?,
        )
        .await?;
    anyhow::ensure!(
        rejected.is_empty(),
        "the server rejected uploaded outputs: {rejected:?}"
    );
    peer.complete(&assignment).await?;
    timestamps
        .completions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(Instant::now());
    Ok(())
}

fn build_output_from_derivation_output(
    output: &gradient_wire::types::DerivationOutput,
) -> BuildOutput {
    let hash = output
        .path
        .strip_prefix("/nix/store/")
        .and_then(|name| name.split_once('-'))
        .map(|(hash, _)| hash.to_owned())
        .unwrap_or_default();
    BuildOutput {
        name: output.name.clone(),
        store_path: output.path.clone(),
        hash,
        nar_size: None,
        nar_hash: None,
        products: Vec::new(),
    }
}

async fn compress_outputs_for_upload(
    build: &BuildSpec,
    nars: &HashMap<String, Vec<u8>>,
) -> anyhow::Result<Vec<UploadedNar>> {
    let mut compressed = Vec::with_capacity(build.outputs.len());
    for output in &build.outputs {
        let path = &output.path;
        let nar = nars
            .get(path)
            .with_context(|| format!("the workload has no NAR for the output {path}"))?;
        let source = NarSource::Raw {
            nar: nar.clone(),
            references: Vec::new(),
            deriver: Some(build.drv_path.clone()),
            ca: None,
        };
        compressed.push(read_compress_nar(path, &source).await?);
    }
    Ok(compressed)
}
