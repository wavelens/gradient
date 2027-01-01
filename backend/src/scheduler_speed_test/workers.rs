/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Context;
use gradient_util::nar::single_file_nar;
use gradient_wire::messages::{
    CACHE_QUERY_TIMEOUT, ClientMessage, GradientCapabilities, ServerMessage,
};
use gradient_wire::types::{
    BuildOutput, BuildSpec, BuildStage, JobKind, JobUpdateKind, QueryMode, UploadedNar,
};
use gradient_worker_client::nar::{NarSource, read_compress_nar};
use gradient_worker_client::nar_send_compressed::CompressionSemaphores;
use gradient_worker_client::testing::{Assignment, ProtoPeer};
use serde::Serialize;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;

use super::server::{SpeedTestServer, build_worker_id};
use super::workload::DependencyOutputs;

pub(crate) const CPU_REPORT_INTERVAL: Duration = Duration::from_secs(10);
pub(crate) const BUILD_DURATION: Duration = Duration::from_millis(100);
const LARGE_CACHE_QUERY_EVERY_N_BUILDS: usize = 16;
const MAX_STORE_PATHS_PER_CLOSURE_QUERY: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum QueryPathSet {
    DirectInputs,
    InputClosure,
}

pub(crate) struct CacheQueryRecord {
    pub kind: QueryPathSet,
    pub paths: usize,
    pub found: usize,
    pub failed: bool,
    pub latency_ms: f64,
}

type QueryReplySenders = HashMap<String, oneshot::Sender<Option<usize>>>;

pub(crate) struct CacheQueryRecorder {
    dependency_outputs: DependencyOutputs,
    records: Mutex<Vec<CacheQueryRecord>>,
    reply_senders: Mutex<QueryReplySenders>,
    started_builds: AtomicUsize,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
}

impl CacheQueryRecorder {
    pub fn new(dependency_outputs: DependencyOutputs) -> Self {
        Self {
            dependency_outputs,
            records: Mutex::default(),
            reply_senders: Mutex::default(),
            started_builds: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
        }
    }

    pub fn take_records(&self) -> Vec<CacheQueryRecord> {
        std::mem::take(&mut *self.records.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub fn max_in_flight(&self) -> usize {
        self.max_in_flight.load(Ordering::Relaxed)
    }

    async fn ask_direct_inputs(&self, peer: &ProtoPeer, job_id: &str, drv_path: &str) {
        let paths = self.dependency_outputs.direct(drv_path);
        self.ask(peer, job_id, QueryPathSet::DirectInputs, paths)
            .await;
    }

    async fn ask_input_closure_on_every_nth_build(
        &self,
        peer: &ProtoPeer,
        job_id: &str,
        drv_path: &str,
    ) {
        if !self
            .started_builds
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(LARGE_CACHE_QUERY_EVERY_N_BUILDS)
        {
            return;
        }
        let paths = self
            .dependency_outputs
            .closure(drv_path, MAX_STORE_PATHS_PER_CLOSURE_QUERY);
        self.ask(peer, job_id, QueryPathSet::InputClosure, paths)
            .await;
    }

    async fn ask(&self, peer: &ProtoPeer, job_id: &str, kind: QueryPathSet, paths: Vec<String>) {
        if paths.is_empty() {
            return;
        }
        let query_id = format!("{job_id}:{kind:?}");
        let (reply, replied) = oneshot::channel();
        self.reply_senders
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(query_id.clone(), reply);
        let in_flight = self.in_flight.fetch_add(1, Ordering::Relaxed) + 1;
        self.max_in_flight.fetch_max(in_flight, Ordering::Relaxed);
        let asked = paths.len();
        let started = Instant::now();
        let sent = peer
            .send(ClientMessage::CacheQuery {
                job_id: job_id.to_owned(),
                query_id: query_id.clone(),
                nar_sizes: vec![None; asked],
                paths,
                mode: QueryMode::Pull,
                external: false,
            })
            .await;
        let found = match sent {
            Ok(()) => tokio::time::timeout(CACHE_QUERY_TIMEOUT, replied)
                .await
                .ok()
                .and_then(Result::ok)
                .flatten(),
            Err(_) => None,
        };
        let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
        self.in_flight.fetch_sub(1, Ordering::Relaxed);
        self.reply_senders
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&query_id);
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(CacheQueryRecord {
                kind,
                paths: asked,
                found: found.unwrap_or(0),
                failed: found.is_none(),
                latency_ms,
            });
    }

    fn deliver(&self, query_id: &str, found: Option<usize>) {
        let sender = self
            .reply_senders
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(query_id);
        if let Some(sender) = sender {
            let _ = sender.send(found);
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct WorkerFrameCounts {
    pub to_server: u64,
    pub from_server: u64,
}

#[derive(Default)]
struct JobTimestamps {
    first_assigned_at_by_drv: Mutex<HashMap<String, Instant>>,
    completions: Mutex<Vec<(String, Instant)>>,
    unmatched_slot_free_times: Mutex<HashMap<String, VecDeque<Instant>>>,
    dispatch_latencies_ms: Mutex<Vec<f64>>,
    step_durations_ms: Mutex<BTreeMap<&'static str, Vec<f64>>>,
}

pub(crate) struct WorkerTimings {
    pub slot_freed_to_assigned_ms: Vec<f64>,
    pub step_durations_ms: BTreeMap<&'static str, Vec<f64>>,
}

impl JobTimestamps {
    fn record_step_millis(&self, step: &'static str, started: Instant) {
        self.step_durations_ms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(step)
            .or_default()
            .push(started.elapsed().as_secs_f64() * 1000.0);
    }

    fn record_free_slot(&self, worker_id: &str) {
        self.unmatched_slot_free_times
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(worker_id.to_owned())
            .or_default()
            .push_back(Instant::now());
    }

    fn record_freed_slot_wait_ms(&self, worker_id: &str) {
        let freed_at = self
            .unmatched_slot_free_times
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(worker_id)
            .and_then(VecDeque::pop_front);
        if let Some(freed_at) = freed_at {
            self.dispatch_latencies_ms
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(freed_at.elapsed().as_secs_f64() * 1000.0);
        }
    }
}

pub(crate) struct SimulatedWorker {
    worker_id: String,
    pending_jobs: AtomicU32,
    cpu_percent_per_build: f32,
    cache_check_done: watch::Receiver<bool>,
}

impl SimulatedWorker {
    pub(crate) fn new(
        worker_id: String,
        cpu_percent_per_build: f32,
        cache_check_done: watch::Receiver<bool>,
    ) -> Self {
        Self {
            worker_id,
            pending_jobs: AtomicU32::new(0),
            cpu_percent_per_build,
            cache_check_done,
        }
    }

    fn cpu_usage_percent(&self) -> f32 {
        let running = self.pending_jobs.load(Ordering::Relaxed);
        (running as f32 * self.cpu_percent_per_build).min(100.0)
    }
}

type JobWakeSenders = HashMap<String, oneshot::Sender<()>>;
type NarForOutput = fn(&str) -> Option<Vec<u8>>;

pub(crate) fn output_path_nar(path: &str) -> Option<Vec<u8>> {
    Some(single_file_nar(path.as_bytes(), false))
}

pub(crate) struct SimulatedBuildWorkers {
    worker_connections: Vec<Arc<ProtoPeer>>,
    timestamps: Arc<JobTimestamps>,
    message_loops: JoinSet<()>,
    first_failure: Arc<watch::Sender<Option<String>>>,
    cache_queries: Arc<CacheQueryRecorder>,
}

impl SimulatedBuildWorkers {
    pub async fn connect(
        server: &SpeedTestServer,
        workers: usize,
        slots: u32,
        cpu_percent_per_build: f32,
        cache_check_done: &watch::Receiver<bool>,
        nar_for_output: NarForOutput,
        cache_queries: Arc<CacheQueryRecorder>,
    ) -> anyhow::Result<Self> {
        let timestamps = Arc::new(JobTimestamps::default());
        let first_failure = Arc::new(watch::Sender::new(None));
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
            let simulated = Arc::new(SimulatedWorker::new(
                id,
                cpu_percent_per_build,
                cache_check_done.clone(),
            ));
            send_worker_metrics(&peer, 0.0).await?;
            message_loops.spawn({
                let peer = Arc::clone(&peer);
                let simulated = Arc::clone(&simulated);
                async move {
                    tokio::time::sleep(CPU_REPORT_INTERVAL).await;
                    send_heartbeat(&peer, &simulated).await;
                }
            });
            message_loops.spawn(run_worker_message_loop(
                Arc::clone(&peer),
                simulated,
                messages,
                nar_for_output,
                Arc::clone(&timestamps),
                Arc::clone(&first_failure),
                Arc::clone(&cache_queries),
            ));
            worker_connections.push(peer);
        }
        Ok(Self {
            worker_connections,
            timestamps,
            message_loops,
            first_failure,
            cache_queries,
        })
    }

    pub fn completion_times(&self) -> Vec<Instant> {
        self.timestamps
            .completions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(_, at)| *at)
            .collect()
    }

    pub fn completion_time_by_path(&self) -> HashMap<String, Instant> {
        self.timestamps
            .completions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    pub fn assigned_derivation_count(&self) -> usize {
        self.timestamps
            .first_assigned_at_by_drv
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    pub fn first_assigned_times(&self) -> HashMap<String, Instant> {
        self.timestamps
            .first_assigned_at_by_drv
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn worker_timings(&self) -> WorkerTimings {
        WorkerTimings {
            slot_freed_to_assigned_ms: self
                .timestamps
                .dispatch_latencies_ms
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            step_durations_ms: self
                .timestamps
                .step_durations_ms
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        }
    }

    pub fn first_assignment(&self) -> Option<Instant> {
        self.first_assigned_times().into_values().min()
    }

    pub fn cache_queries(&self) -> &CacheQueryRecorder {
        &self.cache_queries
    }

    pub fn wait_for_first_failure(&self) -> impl Future<Output = anyhow::Error> + use<> {
        let mut failures = self.first_failure.subscribe();
        async move {
            let Ok(failure) = failures.wait_for(Option::is_some).await else {
                return std::future::pending().await;
            };
            anyhow::Error::msg(failure.clone().unwrap_or_default())
        }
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

pub(crate) async fn send_heartbeat(peer: &ProtoPeer, simulated: &SimulatedWorker) {
    let mut ticks = tokio::time::interval(CPU_REPORT_INTERVAL);
    loop {
        ticks.tick().await;
        if send_worker_metrics(peer, simulated.cpu_usage_percent())
            .await
            .is_err()
        {
            return;
        }
    }
}

pub(crate) async fn send_worker_metrics(
    peer: &ProtoPeer,
    cpu_usage_pct: f32,
) -> anyhow::Result<()> {
    peer.send(ClientMessage::WorkerMetrics {
        cpu_usage_pct,
        ram_free_mb: 1_000_000,
        disk_speed_mbps: None,
        upload_speed_mbps: None,
        download_speed_mbps: None,
        build_peak_ram_mb: None,
        lifetime_left_secs: None,
        exec: None,
        running_build_cpu_ram_samples: None,
        disk_space: None,
    })
    .await?;
    Ok(())
}

async fn run_worker_message_loop(
    peer: Arc<ProtoPeer>,
    simulated: Arc<SimulatedWorker>,
    mut messages: mpsc::UnboundedReceiver<ServerMessage>,
    nar_for_output: NarForOutput,
    timestamps: Arc<JobTimestamps>,
    first_failure: Arc<watch::Sender<Option<String>>>,
    cache_queries: Arc<CacheQueryRecorder>,
) {
    let worker_id = simulated.worker_id.clone();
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
                simulated.pending_jobs.fetch_add(1, Ordering::Relaxed);
                if let Some(build) = job.build_spec() {
                    timestamps.record_freed_slot_wait_ms(&worker_id);
                    timestamps
                        .first_assigned_at_by_drv
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .entry(build.drv_path.clone())
                        .or_insert_with(Instant::now);
                }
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
                let (peer, simulated, timestamps, first_failure, cache_queries, worker_id) = (
                    Arc::clone(&peer),
                    Arc::clone(&simulated),
                    Arc::clone(&timestamps),
                    Arc::clone(&first_failure),
                    Arc::clone(&cache_queries),
                    worker_id.clone(),
                );
                jobs.spawn(async move {
                    let job_id = assignment.job_id.clone();
                    let outcome = run_build_job(
                        &peer,
                        &simulated,
                        assignment,
                        inputs_committed_rx,
                        nar_for_output,
                        &timestamps,
                        &cache_queries,
                    )
                    .await;
                    simulated.pending_jobs.fetch_sub(1, Ordering::Relaxed);
                    match outcome {
                        Ok(()) => timestamps.record_free_slot(&worker_id),
                        Err(error) => record_first_failure(
                            &first_failure,
                            format!("the simulated build job {job_id} failed: {error:#}"),
                        ),
                    }
                });
            }
            ServerMessage::InputsCommitted { job_id, .. } => {
                if let Some(wake) = job_wake_senders_by_id.remove(&job_id) {
                    let _ = wake.send(());
                }
            }
            ServerMessage::AbortJob { job_id, .. } => {
                job_wake_senders_by_id.remove(&job_id);
            }
            ServerMessage::CacheStatus { query_id, cached } => {
                cache_queries.deliver(&query_id, Some(cached.len()));
            }
            ServerMessage::CacheError { query_id, .. } => {
                cache_queries.deliver(&query_id, None);
            }
            _ => {}
        }
        while let Some(joined) = jobs.try_join_next() {
            if let Err(error) = joined {
                record_first_failure(
                    &first_failure,
                    format!("a simulated build job of the worker {worker_id} panicked: {error}"),
                );
            }
        }
    }
    let in_flight = jobs.len();
    record_first_failure(
        &first_failure,
        format!(
            "the connection of the worker {worker_id} closed while {in_flight} jobs were in flight"
        ),
    );
}

fn record_first_failure(first_failure: &watch::Sender<Option<String>>, failure: String) {
    first_failure.send_if_modified(|current| {
        if current.is_some() {
            return false;
        }
        *current = Some(failure);
        true
    });
}

async fn run_build_job(
    peer: &ProtoPeer,
    simulated: &SimulatedWorker,
    assignment: Assignment,
    inputs_committed_rx: Option<oneshot::Receiver<()>>,
    nar_for_output: NarForOutput,
    timestamps: &JobTimestamps,
    cache_queries: &CacheQueryRecorder,
) -> anyhow::Result<()> {
    let Some(build) = assignment.job.build_spec() else {
        anyhow::bail!(
            "the server assigned a job that is not a build: {:?}",
            assignment.job
        );
    };
    let job_started = Instant::now();
    peer.send(ClientMessage::AssignJobResponse {
        job_id: assignment.job_id.clone(),
        accepted: true,
        reason: None,
        endpoint: None,
        job_limit_exceeded: false,
    })
    .await?;
    if let Some(woken) = inputs_committed_rx
        && woken.await.is_err()
    {
        return Ok(());
    }
    timestamps.record_step_millis("inputs committed", job_started);
    let update = |update| ClientMessage::JobUpdate {
        job_id: assignment.job_id.clone(),
        assignment_id: assignment.assignment_id.clone(),
        update,
        update_number: 0,
    };
    peer.send(update(JobUpdateKind::Building {
        build_id: build.build_id.clone(),
    }))
    .await?;
    peer.send(update(JobUpdateKind::Stage(BuildStage::Prefetch)))
        .await?;
    let step_started = Instant::now();
    cache_queries
        .ask_direct_inputs(peer, &assignment.job_id, &build.drv_path)
        .await;
    timestamps.record_step_millis("direct input cache query", step_started);
    peer.send(update(JobUpdateKind::Stage(BuildStage::Build)))
        .await?;
    let _ = simulated
        .cache_check_done
        .clone()
        .wait_for(|done| *done)
        .await;
    tokio::join!(
        tokio::time::sleep(BUILD_DURATION),
        cache_queries.ask_input_closure_on_every_nth_build(
            peer,
            &assignment.job_id,
            &build.drv_path
        ),
    );
    peer.send(update(JobUpdateKind::BuildOutput {
        build_id: build.build_id.clone(),
        outputs: build
            .outputs
            .iter()
            .map(build_output_from_derivation_output)
            .collect(),
        metrics: None,
        substituted: false,
        used_compile_cache: false,
    }))
    .await?;
    peer.send(update(JobUpdateKind::Stage(BuildStage::Upload)))
        .await?;
    let step_started = Instant::now();
    let rejected = peer
        .upload_outputs(
            &assignment,
            false,
            compress_outputs_for_upload(build, nar_for_output).await?,
        )
        .await?;
    anyhow::ensure!(
        rejected.is_empty(),
        "the server rejected uploaded outputs: {rejected:?}"
    );
    timestamps.record_step_millis("upload", step_started);
    let step_started = Instant::now();
    peer.complete(&assignment).await?;
    timestamps.record_step_millis("completion report", step_started);
    timestamps.record_step_millis("whole job", job_started);
    timestamps
        .completions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((build.drv_path.clone(), Instant::now()));
    Ok(())
}

pub(crate) fn build_output_from_derivation_output(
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

pub(crate) async fn compress_outputs_for_upload(
    build: &BuildSpec,
    nar_for_output: NarForOutput,
) -> anyhow::Result<Vec<UploadedNar>> {
    let semaphores = CompressionSemaphores::default();
    let mut compressed = Vec::with_capacity(build.outputs.len());
    for output in &build.outputs {
        let path = &output.path;
        let nar = nar_for_output(path)
            .with_context(|| format!("the workload has no NAR for the output {path}"))?;
        let source = NarSource::Raw {
            nar,
            references: Vec::new(),
            deriver: Some(build.drv_path.clone()),
            ca: None,
        };
        compressed.push(read_compress_nar(&semaphores, path, &source).await?);
    }
    Ok(compressed)
}
