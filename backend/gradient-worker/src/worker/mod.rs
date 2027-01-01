/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub(crate) mod cluster;
mod early_input_download_worker;
mod eval_limit;
mod id;
mod jobs;
mod local_store_path_bloom_filter_sender;
mod message_loop;
mod slots;
#[cfg(feature = "exec")]
mod vm_report;

use std::marker::PhantomData;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use gradient_sources::RepositoryCache;
use gradient_wire::messages::{ClientMessage, RunningAssignment};
use gradient_wire::traits::WorkerStore;
use tracing::{info, warn};

use crate::compiler_cache::RustOutputFolder;
use crate::config::WorkerConfig;
use crate::connection_state::{Connected, Disconnected, Side};
#[cfg(feature = "exec")]
use crate::exec::reattach::ResumedJob;
use crate::executor::eval_cache_cleanup_by_size::trim_eval_cache;
use crate::executor::worker_unpack_dir::WorkerUnpackDir;
use crate::executor::{JobExecutor, WorkerEvaluator};
use crate::nix::store::LocalNixStore;
use crate::proto::credentials::parse_allowlist_entries_and_build_http_client;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use gradient_worker_client::connection::ProtoConnection;
use gradient_worker_client::connection::handshake::{perform_dialed_handshake, perform_handshake};
use gradient_worker_client::reconnect::RunOutcome;
use tokio_util::sync::CancellationToken;

pub(crate) use eval_limit::{extra_eval_memory_check, update_eval_limit_from_host_usage};
pub(crate) use id::load_or_generate_id;
use jobs::WorkerJobs;
use local_store_path_bloom_filter_sender::build_local_store_bloom_filter_chunks;
pub(crate) use slots::JobSlotCounts;
use slots::SessionSlots;

pub(crate) use jobs::clear_job_logs;

const WRITER_FLUSH_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

const CONNECTION_POOL_REPLACE_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(15 * 60);

pub struct Worker<S> {
    config: WorkerConfig,
    executor: JobExecutor,
    jobs: Arc<WorkerJobs>,
    session_slots: SessionSlots,
    conn_state: S,
    _marker: PhantomData<S>,
}

impl Worker<Connected> {
    pub async fn from_accepted(
        ws: tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        config: WorkerConfig,
        executor: JobExecutor,
        slot_counts: Arc<JobSlotCounts>,
    ) -> Result<Self> {
        let mut conn = ProtoConnection::from_accepted(ws)
            .with_max_protocol_version(config.max_protocol_version)?;
        let http_client_for_git_urls_limited_to_allowed_destinations = perform_setup(
            &mut conn,
            &config,
            Side::Inbound,
            Vec::new(),
            &executor,
            &*executor.store,
        )
        .await?;
        let session_slots = slot_counts.register_session();
        Ok(Self {
            jobs: Arc::new(WorkerJobs::new(&config, session_slots.usage())),
            session_slots,
            config,
            executor,
            conn_state: Connected {
                conn,
                side: Side::Inbound,
                http_client_for_git_urls_limited_to_allowed_destinations,
            },
            _marker: PhantomData,
        })
    }
}

impl Worker<Disconnected> {
    pub fn start(
        config: WorkerConfig,
        executor: JobExecutor,
        slot_counts: Arc<JobSlotCounts>,
    ) -> Self {
        let session_slots = slot_counts.register_session();
        Self {
            jobs: Arc::new(WorkerJobs::new(&config, session_slots.usage())),
            session_slots,
            config,
            executor,
            conn_state: Disconnected,
            _marker: PhantomData,
        }
    }

    #[cfg(feature = "exec")]
    pub fn register_resumed_jobs(&self, resumed: Vec<ResumedJob>) {
        for job in resumed {
            resume_exec_job(&self.jobs, &self.executor, job);
        }
    }

    pub async fn connect(&self, server_url: &str) -> Result<Connected> {
        let mut conn = ProtoConnection::open_with_max_protocol_version(
            server_url,
            self.config.max_protocol_version,
        )
        .await?;
        let http_client_for_git_urls_limited_to_allowed_destinations = perform_setup(
            &mut conn,
            &self.config,
            Side::Outbound,
            self.jobs.running_assignments(),
            &self.executor,
            &*self.executor.store,
        )
        .await?;
        Ok(Connected {
            conn,
            side: Side::Outbound,
            http_client_for_git_urls_limited_to_allowed_destinations,
        })
    }

    pub fn into_connected(self, connected: Connected) -> Worker<Connected> {
        let Worker {
            config,
            executor,
            jobs,
            session_slots,
            ..
        } = self;

        Worker {
            config,
            executor,
            jobs,
            session_slots,
            conn_state: connected,
            _marker: PhantomData,
        }
    }
}

impl Worker<Connected> {
    pub async fn run(self, stop: CancellationToken) -> (Worker<Disconnected>, Result<RunOutcome>) {
        let Worker {
            config,
            executor,
            jobs,
            session_slots,
            conn_state:
                Connected {
                    conn,
                    side,
                    http_client_for_git_urls_limited_to_allowed_destinations,
                },
            ..
        } = self;

        let (writer, reader, flush) = conn.split();
        let mut state = message_loop::MessageLoopState::new(
            writer,
            side,
            &jobs,
            session_slots,
            config.clone(),
            executor.clone(),
            http_client_for_git_urls_limited_to_allowed_destinations,
        );
        let outcome = message_loop::run_message_loop(&mut state, reader, stop.clone()).await;
        let session_slots = state.disconnect_and_return_slots();
        jobs.end_session();

        // Only background tasks can still hold a writer clone at this point.
        // A stopping worker must see its last reports leave the queue.
        // A session ending for a reconnect is closing at once.
        if stop.is_cancelled() {
            flush.flush(WRITER_FLUSH_BUDGET).await;
        } else {
            flush.close();
        }

        let disconnected = Worker {
            config,
            executor,
            jobs,
            session_slots,
            conn_state: Disconnected,
            _marker: PhantomData,
        };

        let result = outcome.map(|end| match end {
            _ if end.draining => RunOutcome::Drained,
            _ if end.refused => RunOutcome::Refused,
            _ => RunOutcome::CleanDisconnect,
        });

        (disconnected, result)
    }
}

pub(crate) async fn build_executor(config: &WorkerConfig) -> Result<JobExecutor> {
    let store = LocalNixStore::connect(config.nix_daemon_max_connections().get())?
        .with_early_build_outputs(config.uncommitted_store_paths_dir())?;
    let evaluator = WorkerEvaluator::new(
        config.fork_workers(),
        config.eval.max_rss.get(),
        config.memory_guard()?,
        config.eval_cache_dir(),
        config.eval.cache_share,
        config.eval.metrics,
        (config.eval.request_timeout > 0)
            .then(|| std::time::Duration::from_secs(config.eval.request_timeout)),
    );
    let rust_output_folder = open_rust_output_folder(config);
    start_pool_refresh_and_cache_cleanup(
        store.clone(),
        config.eval_cache_dir().into(),
        config.eval.max_eval_cache_mb.saturating_mul(1024 * 1024),
        rust_output_folder.clone(),
    );
    let gcroots = crate::nix::gcroots::GcRootKeeper::new(
        &config.gcroots_dir,
        std::sync::Arc::new(store.clone()),
    );
    if let Err(e) = gcroots.purge_all().await {
        tracing::warn!(error = %e, "gcroot purge failed at startup; continuing");
    }
    if let Err(e) = store.delete_unbuilt_early_build_records().await {
        tracing::warn!(error = %format!("{e:#}"), "Workers cannot check at startup which outputs of builds that stopped early are in the Nix store. Workers keep treating all of them as unusable.");
    }
    let unpack_dir = config.nar_unpack_dir();
    let unpack_dir =
        WorkerUnpackDir::clear_and_lock_process_folder(&unpack_dir).with_context(|| {
            format!(
                "prepare the folder for unpacked build outputs below {}",
                unpack_dir.display()
            )
        })?;
    let repositories_dir = config.repositories_dir();
    let repository_cache =
        RepositoryCache::create_fresh(repositories_dir.clone()).with_context(|| {
            format!(
                "Cannot empty the directory for Git repositories {}.",
                repositories_dir.display()
            )
        })?;
    let executor = JobExecutor::new(
        store,
        evaluator,
        repository_cache,
        gcroots,
        config.ssh_bin.clone(),
        crate::executor::log_limit::LogRateLimits {
            burst_bytes_per_min: config.log.burst_bytes_per_min,
            sustained_bytes_per_hour: config.log.sustained_bytes_per_hour,
        },
        config.log.fetch_from_store,
        crate::executor::BuildHost {
            build_cores: config.build_cores(),
            cpu_core_score: config.cpu_core_score(),
        },
        unpack_dir,
        rust_output_folder,
    );
    Ok(executor)
}

fn open_rust_output_folder(config: &WorkerConfig) -> Option<RustOutputFolder> {
    let folder = config.build.compile_cache_dir.clone()?;
    RustOutputFolder::open(folder, config.build.max_compile_cache_mb)
        .inspect_err(|error| {
            warn!(%error, "Opening the folder for the compile cache failed. Builds run without a cache.");
        })
        .ok()
}

fn start_pool_refresh_and_cache_cleanup(
    store: LocalNixStore,
    eval_cache_dir: PathBuf,
    max_eval_cache_bytes: u64,
    rust_output_folder: Option<RustOutputFolder>,
) {
    #[expect(
        clippy::disallowed_methods,
        reason = "outlives every session; ends with the process"
    )]
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(CONNECTION_POOL_REPLACE_INTERVAL);
        loop {
            interval.tick().await;
            store.reset_connection_pool().await;
            let eval_cache_dir = eval_cache_dir.clone();
            let trimmed = tokio::task::spawn_blocking(move || {
                trim_eval_cache(&eval_cache_dir, max_eval_cache_bytes)
            })
            .await;
            match trimmed {
                Ok(Ok(0)) => {}
                Ok(Ok(bytes)) => tracing::debug!(bytes, "deleted old eval cache files"),
                Ok(Err(e)) => {
                    warn!(error = %e, "Can't delete cache files from old evaluations.");
                }
                Err(e) => warn!(error = %e, "Can't delete cache files from old evaluations."),
            }
            if let Some(folder) = &rust_output_folder
                && let Err(error) = folder.trim_unused_files().await
            {
                warn!(error = %format!("{error:#}"), "failed to delete unused compiler files");
            }
        }
    });
}

#[cfg(feature = "exec")]
fn resume_exec_job(jobs: &Arc<WorkerJobs>, executor: &JobExecutor, resumed: ResumedJob) {
    let job_id = resumed.stored.job_id.clone();
    let assignment_id = resumed.stored.assignment_id.clone();
    let cluster = resumed.stored.cluster_attempt_id.clone();
    let executor = executor.clone();
    jobs.resume_job(
        job_id,
        assignment_id,
        cluster,
        move |mut updater, abort, inbox| {
            Box::pin(async move {
                executor
                    .resume_exec_job(resumed, &mut updater, abort, inbox)
                    .await
            })
        },
    );
}

async fn perform_setup(
    conn: &mut ProtoConnection,
    config: &WorkerConfig,
    side: Side,
    running: Vec<RunningAssignment>,
    executor: &JobExecutor,
    store: &(impl WorkerStore + ?Sized),
) -> Result<HttpClientForUserSuppliedUrls> {
    let peer_id = load_or_generate_id(&config.base_dir, config.id.as_deref())
        .context("load or generate persistent worker ID")?;
    let handshake = match side {
        Side::Inbound => {
            perform_dialed_handshake(
                conn,
                peer_id,
                config.accepted_server_tokens()?,
                config.capabilities(),
            )
            .await?
        }
        Side::Outbound => {
            perform_handshake(conn, peer_id, config.peer_tokens()?, config.capabilities()).await?
        }
    };
    info!(
        ?side,
        negotiated = ?handshake.negotiated,
        version = handshake.version,
        "capabilities negotiated"
    );
    let http_client_for_git_urls_limited_to_allowed_destinations =
        parse_allowlist_entries_and_build_http_client(&handshake.user_url_destination_allowlist)?;
    executor.start_exec_session();
    conn.send(ClientMessage::RunningJobs {
        assignments: running,
    })
    .await?;
    let exec_inventory = executor
        .exec_inventory()
        .filter(|_| handshake.negotiated.exec);
    let runs_exec = exec_inventory.is_some();
    if handshake.negotiated.build || runs_exec {
        let architectures = if config.system.architectures.is_empty() {
            vec![crate::config::host_system()]
        } else {
            config.system.architectures.clone()
        };
        let system_features = if config.system.features.is_empty() {
            crate::nix::system_features::detect().await
        } else {
            config.system.features.clone()
        };
        let host = crate::metrics::host_static();
        let ram_total_mb = config.system.ram_to_report(host.ram_total_mb);
        let cpu_core_score = config.cpu_core_score();
        info!(
            ?architectures,
            ?system_features,
            max_concurrent_builds = config.build.max_concurrent.get(),
            cpu_count = host.cpu_count,
            ram_total_mb,
            cpu_core_score,
            "advertising build capabilities"
        );
        conn.send(ClientMessage::WorkerCapabilities {
            architectures,
            system_features,
            max_concurrent_builds: config.build.max_concurrent.get(),
            cpu_count: host.cpu_count,
            ram_total_mb,
            cpu_core_score,
            zone: config.zone.clone().filter(|z| !z.is_empty()),
            endpoint: config.endpoint.clone().filter(|e| !e.is_empty()),
            build_cores: config.build_cores().map(std::num::NonZeroU32::get),
            exec: exec_inventory.map(Box::new),
        })
        .await?;
    }
    for chunk in build_local_store_bloom_filter_chunks(store)
        .await
        .into_iter()
        .flatten()
    {
        conn.send(chunk.into()).await?;
    }
    Ok(http_client_for_git_urls_limited_to_allowed_destinations)
}

#[cfg(test)]
pub(crate) fn test_executor(gcroots: &std::path::Path) -> JobExecutor {
    let store =
        LocalNixStore::connect_at("/var/empty/gradient-nonexistent.sock", 1).expect("lazy connect");
    test_executor_with_store(gcroots, store)
}

#[cfg(test)]
pub(crate) fn test_executor_with_store(
    gcroots: &std::path::Path,
    store: LocalNixStore,
) -> JobExecutor {
    let config = WorkerConfig {
        base_dir: gcroots.to_owned(),
        ..WorkerConfig::default()
    };
    let store = store
        .with_early_build_outputs(gcroots.join("uncommitted-store-paths"))
        .expect("directory for the outputs of early builds");
    JobExecutor::new(
        store.clone(),
        WorkerEvaluator::new(
            std::num::NonZeroUsize::MIN,
            0,
            config.memory_guard().expect("default memory guard"),
            String::new(),
            false,
            false,
            None,
        ),
        RepositoryCache::create_fresh(gcroots.join("repositories")).expect("repository cache"),
        crate::nix::gcroots::GcRootKeeper::new(
            gcroots.to_str().expect("utf-8 path"),
            Arc::new(store),
        ),
        "ssh".into(),
        crate::executor::log_limit::LogRateLimits {
            burst_bytes_per_min: 0,
            sustained_bytes_per_hour: 0,
        },
        false,
        crate::executor::BuildHost {
            build_cores: None,
            cpu_core_score: 0,
        },
        WorkerUnpackDir::clear_and_lock_process_folder(&config.nar_unpack_dir())
            .expect("unpack folder"),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_test_support::prelude::{FakeWorkerStore, MockProtoServer};
    use gradient_util::nix_hash::nix32_encode;
    use gradient_wire::messages::{
        BuildFailureKind, BuildJob, GradientCapabilities, Job, JobKind, JobUpdateKind,
        ServerMessage,
    };
    use gradient_wire::worker_store_path_bloom_filter::{
        BloomFilterBitArrayChunk, WorkerStorePathBloomFilterChunkCollector,
        decode_store_path_hash_into_two_u64_words,
    };
    use jobs::Registered;

    fn disconnected_worker(base: &std::path::Path) -> Worker<Disconnected> {
        disconnected_worker_with_shared_slots(base, &JobSlotCounts::new(1, 1, 0))
    }

    fn disconnected_worker_with_shared_slots(
        base: &std::path::Path,
        slot_counts: &Arc<JobSlotCounts>,
    ) -> Worker<Disconnected> {
        let config = WorkerConfig {
            base_dir: base.to_owned(),
            ..WorkerConfig::default()
        };
        let session_slots = slot_counts.register_session();
        Worker {
            jobs: Arc::new(WorkerJobs::new(&config, session_slots.usage())),
            session_slots,
            executor: test_executor(base),
            config,
            conn_state: Disconnected,
            _marker: PhantomData,
        }
    }

    async fn reconnected(
        worker: Worker<Disconnected>,
    ) -> (
        gradient_test_support::prelude::MockServerConn,
        Worker<Connected>,
    ) {
        let server = MockProtoServer::bind().await;
        let (sc, conn) = tokio::join!(
            async {
                let mut sc = server.accept().await;
                sc.handshake(GradientCapabilities::default()).await.unwrap();
                sc
            },
            worker.connect(server.url())
        );
        (sc, worker.into_connected(conn.unwrap()))
    }

    #[tokio::test]
    async fn test_worker_sends_final_bloom_filter_chunk_before_first_request_job_and_reassembled_filter_contains_all_fake_store_paths()
     {
        let base = tempfile::tempdir().unwrap();
        let config = WorkerConfig {
            base_dir: base.path().to_owned(),
            ..WorkerConfig::default()
        };
        let hashes: Vec<String> = (0u8..50).map(|n| nix32_encode(&[n; 20])).collect();
        let store = FakeWorkerStore::new().with_present_paths(
            hashes
                .iter()
                .map(|hash| format!("/nix/store/{hash}-fake-output")),
        );
        let server = MockProtoServer::bind().await;
        let (mut sc, conn) = tokio::join!(server.accept(), ProtoConnection::open(server.url()));
        let mut conn = conn.unwrap();

        let script = async {
            sc.handshake(GradientCapabilities::default()).await.unwrap();
            let mut collector = WorkerStorePathBloomFilterChunkCollector::default();
            sc.recv_until(|msg| match msg {
                ClientMessage::WorkerLocalStoreBloomFilterChunk {
                    bit_count,
                    probe_count,
                    offset,
                    bits,
                    is_final,
                } => collector
                    .add_chunk_and_return_complete_filter_if_final_chunk(BloomFilterBitArrayChunk {
                        bit_count,
                        probe_count,
                        offset,
                        bits,
                        is_final,
                    })
                    .unwrap(),
                ClientMessage::RequestJob { kind } => {
                    panic!("RequestJob {kind:?} before the final Bloom filter chunk")
                }
                _ => None,
            })
            .await
            .unwrap()
        };
        let executor = test_executor(base.path());
        let (setup, filter) = tokio::join!(
            perform_setup(
                &mut conn,
                &config,
                Side::Outbound,
                Vec::new(),
                &executor,
                &store
            ),
            script
        );
        setup.unwrap();

        for hash in &hashes {
            let words = decode_store_path_hash_into_two_u64_words(hash).unwrap();
            assert!(filter.probably_contains_probe_words(words), "{hash}");
        }
    }

    #[tokio::test]
    async fn a_failed_job_report_ends_the_session() {
        let base = tempfile::tempdir().unwrap();
        let worker = disconnected_worker(base.path());
        let jobs = Arc::clone(&worker.jobs);
        let (_sc, worker) = reconnected(worker).await;

        let lose_the_job_lane = async {
            jobs.writer.attached().await;
            jobs.writer.detach();
        };
        let ((_, ended), ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(worker.run(CancellationToken::new()), lose_the_job_lane)
        })
        .await
        .expect("a session that cannot carry job reports ends while the socket stays open");
        ended.unwrap();
    }

    #[tokio::test]
    async fn a_job_finished_while_detached_reports_after_running_jobs() {
        let base = tempfile::tempdir().unwrap();
        let worker = disconnected_worker(base.path());
        let finished = worker.jobs.register(
            "build:1".to_owned(),
            JobKind::Build,
            "dispatch-1".to_owned(),
            None,
            false,
        );
        finished
            .done_tx
            .send(("build:1".to_owned(), Ok(())))
            .unwrap();

        let (mut sc, worker) = reconnected(worker).await;

        let script = async {
            let listed = sc
                .recv_until(|msg| match msg {
                    ClientMessage::RunningJobs { assignments } => Some(assignments),
                    ClientMessage::JobCompleted { .. } => panic!("completed before RunningJobs"),
                    _ => None,
                })
                .await
                .unwrap();
            assert_eq!(
                listed,
                vec![RunningAssignment {
                    assignment_id: "dispatch-1".into(),
                    kind: JobKind::Build,
                }]
            );
            let completed = sc
                .recv_until(|msg| match msg {
                    ClientMessage::JobCompleted { job_id, .. } => Some(job_id),
                    _ => None,
                })
                .await
                .unwrap();
            assert_eq!(completed, "build:1");
            sc.close().await;
        };
        let ((_, ended), ()) = tokio::join!(worker.run(CancellationToken::new()), script);
        ended.unwrap();
    }

    #[tokio::test]
    async fn a_cancelled_server_drain_requests_jobs_again() {
        let base = tempfile::tempdir().unwrap();
        let worker = disconnected_worker(base.path());
        let (mut sc, worker) = reconnected(worker).await;

        let script = async {
            sc.recv_until(|msg| {
                matches!(
                    msg,
                    ClientMessage::JobLimit {
                        kind: JobKind::Build,
                        limit: 1
                    }
                )
                .then_some(())
            })
            .await
            .unwrap();
            sc.send(ServerMessage::Draining).await.unwrap();
            sc.send(ServerMessage::DrainCancelled).await.unwrap();
            let reopened = sc
                .recv_until(|msg| match msg {
                    ClientMessage::JobLimit { kind, limit } if limit > 0 => Some(kind),
                    _ => None,
                })
                .await
                .unwrap();
            assert_eq!(reopened, JobKind::Flake);
            sc.close().await;
        };
        let ((_, ended), ()) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            tokio::join!(worker.run(CancellationToken::new()), script)
        })
        .await
        .expect("the worker asks for jobs after the drain ends");
        ended.unwrap();
    }

    #[tokio::test]
    async fn a_cancelled_stop_token_drains_aborts_the_running_job_as_canceled_and_ends_the_session()
    {
        let base = tempfile::tempdir().unwrap();
        let worker = disconnected_worker(base.path());
        let Registered {
            mut abort, done_tx, ..
        } = worker.jobs.register(
            "build:1".to_owned(),
            JobKind::Build,
            "dispatch-1".to_owned(),
            None,
            false,
        );
        let (mut sc, worker) = reconnected(worker).await;
        let stop = CancellationToken::new();
        stop.cancel();

        let script = async {
            sc.recv_until(|msg| matches!(msg, ClientMessage::Draining).then_some(()))
                .await
                .unwrap();
            abort.aborted().await;
            done_tx.send(("build:1".to_owned(), abort.check())).unwrap();
            let kind = sc
                .recv_until(|msg| match msg {
                    ClientMessage::JobFailed { kind, .. } => Some(kind),
                    ClientMessage::JobCompleted { .. } => {
                        panic!("running job completed instead of aborting on stop")
                    }
                    _ => None,
                })
                .await
                .unwrap();
            assert_eq!(kind, BuildFailureKind::Canceled);
        };
        let ((_, ended), ()) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            tokio::join!(worker.run(stop), script)
        })
        .await
        .expect("end session after the stopped worker sent the aborted job report to the server");
        ended.unwrap();
    }

    #[tokio::test]
    async fn a_worker_runs_the_request_job_flow_against_a_server_capped_at_69() {
        let base = tempfile::tempdir().unwrap();
        let worker = disconnected_worker(base.path());
        let server = MockProtoServer::bind().await;
        let (mut sc, conn) = tokio::join!(
            async {
                let mut sc = server
                    .accept_worker_websocket_with_max_protocol_version(69)
                    .await;
                sc.handshake(GradientCapabilities::default()).await.unwrap();
                sc
            },
            worker.connect(server.url())
        );
        let worker = worker.into_connected(conn.unwrap());

        let script = async {
            while sc.job_request().await.unwrap() != JobKind::Build {}
            sc.send(ServerMessage::AssignJob {
                job_id: "build:1".to_owned(),
                assignment_id: "dispatch-1".to_owned(),
                job: Job::Build(BuildJob {
                    build: Default::default(),
                    requirement: Default::default(),
                }),
                cluster: None,
                ssh_key: None,
                ssh_host_keys: Vec::new(),
                https_git_credentials: Vec::new(),
                uncommitted_input_paths: Vec::new(),
                git_credential_scope: None,
            })
            .await
            .unwrap();
            sc.recv_until(|msg| match msg {
                ClientMessage::JobUpdate {
                    update: JobUpdateKind::Building { .. },
                    ..
                } => Some(()),
                ClientMessage::JobLimit { .. } => panic!("JobLimit sent to a server at 69"),
                _ => None,
            })
            .await
            .unwrap();
            sc.close().await;
        };
        let ((_, ended), ()) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            tokio::join!(worker.run(CancellationToken::new()), script)
        })
        .await
        .expect("the worker asks for a build and reports it as building");
        ended.unwrap();
    }

    #[tokio::test]
    async fn a_reconnect_with_three_running_jobs_sends_running_jobs_before_job_limit_four() {
        let base = tempfile::tempdir().unwrap();
        let worker =
            disconnected_worker_with_shared_slots(base.path(), &JobSlotCounts::new(1, 4, 0));
        let _running: Vec<Registered> = (1..=3)
            .map(|n| {
                worker.jobs.register(
                    format!("build:{n}"),
                    JobKind::Build,
                    format!("dispatch-{n}"),
                    None,
                    false,
                )
            })
            .collect();
        let (mut sc, worker) = reconnected(worker).await;

        let script = async {
            let listed = sc
                .recv_until(|msg| match msg {
                    ClientMessage::RunningJobs { assignments } => Some(assignments),
                    ClientMessage::JobLimit { .. } => panic!("JobLimit before RunningJobs"),
                    _ => None,
                })
                .await
                .unwrap();
            assert_eq!(listed.len(), 3);
            let build_limit = sc
                .recv_until(|msg| match msg {
                    ClientMessage::JobLimit {
                        kind: JobKind::Build,
                        limit,
                    } => Some(limit),
                    _ => None,
                })
                .await
                .unwrap();
            assert_eq!(build_limit, 4);
            sc.close().await;
        };
        let ((_, ended), ()) = tokio::join!(worker.run(CancellationToken::new()), script);
        ended.unwrap();
    }

    #[tokio::test]
    async fn a_reconnect_resends_the_job_limits() {
        let base = tempfile::tempdir().unwrap();
        let expected = vec![
            ClientMessage::JobLimit {
                kind: JobKind::Flake,
                limit: 1,
            },
            ClientMessage::JobLimit {
                kind: JobKind::Build,
                limit: 1,
            },
            ClientMessage::JobLimit {
                kind: JobKind::Exec,
                limit: 0,
            },
        ];
        let mut worker = disconnected_worker(base.path());
        for session in ["first", "second"] {
            let (mut sc, connected) = reconnected(worker).await;
            let script = async {
                let mut limits = Vec::new();
                while limits.len() < expected.len() {
                    let limit = sc
                        .recv_until(|msg| {
                            matches!(msg, ClientMessage::JobLimit { .. }).then_some(msg)
                        })
                        .await
                        .unwrap();
                    limits.push(limit);
                }
                sc.close().await;
                limits
            };
            let ((disconnected, ended), limits) =
                tokio::join!(connected.run(CancellationToken::new()), script);
            ended.unwrap();
            assert_eq!(limits, expected, "{session} session");
            worker = disconnected;
        }
    }

    #[tokio::test]
    async fn a_dead_dialled_session_returns_its_slots_to_the_outbound_session() {
        let base = tempfile::tempdir().unwrap();
        let slot_counts = JobSlotCounts::new(1, 4, 0);
        let dialled = disconnected_worker_with_shared_slots(base.path(), &slot_counts);
        dialled.session_slots.set_used_job_count(&JobKind::Build, 2);
        let outbound = disconnected_worker_with_shared_slots(base.path(), &slot_counts);
        let (mut sc, outbound) = reconnected(outbound).await;

        let script = async {
            let mut next_build_limit = async || {
                sc.recv_until(|msg| match msg {
                    ClientMessage::JobLimit {
                        kind: JobKind::Build,
                        limit,
                    } => Some(limit),
                    _ => None,
                })
                .await
                .unwrap()
            };
            assert_eq!(next_build_limit().await, 2);
            drop(dialled);
            assert_eq!(next_build_limit().await, 4);
            sc.close().await;
        };
        let ((_, ended), ()) = tokio::join!(outbound.run(CancellationToken::new()), script);
        ended.unwrap();
    }
}
