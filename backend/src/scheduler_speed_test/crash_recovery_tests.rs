/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::num::NonZeroUsize;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use gradient_entity::evaluation::{self, EvaluationStatus};
use gradient_fixtures::database::TestDatabase;
use gradient_graph::testing;
use gradient_scheduler::Scheduler;
use gradient_test_support::log_storage::InMemoryLogStorage;
use gradient_types::ids::{EvaluationId, ProjectId};
use gradient_util::shutdown::Shutdown;
use gradient_wire::messages::{
    ClientMessage, GradientCapabilities, JobKind, RunningAssignment, ServerMessage,
};
use gradient_wire::types::{BuildFailureKind, DiscoveredDerivation, JobUpdateKind};
use gradient_worker_client::connection::handshake::perform_handshake;
use gradient_worker_client::connection::reconnecting::ReconnectingWriter;
use gradient_worker_client::connection::{ProtoConnection, WriterFlush};
use sea_orm::sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sea_orm::{ConnectionTrait, DatabaseTransaction, SqlxPostgresConnector, TransactionTrait};
use tempfile::{NamedTempFile, TempDir};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinSet;

use super::fake_binary_cache::FakeCacheServer;
use super::server::{
    EVAL_WORKER_ID, build_test_server_state, seed_scheduler_test_database, start_worker_server,
    worker_connection_settings,
};
use super::server_heap_allocator::{ServerRuntime, build_counted_runtime};
use super::workload::{TestGraphShape, make_synthetic_derivation_graph};

mod early_uploads;

const DEADLINE: Duration = Duration::from_secs(60);
const FLAKE_SOURCE: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source";
const JOB_ID_NOT_HELD_BY_SESSION: &str = "job-not-held-by-session";
const TABLES_READ_BEFORE_RESULT_SAVE: &str = "worker_registration, project";
const TABLES_WRITTEN_BY_RESULT_SAVE: &str = "derivation, entry_point";

#[derive(Clone, Copy, PartialEq)]
enum SessionLoss {
    ServerRestart,
    ConnectionClosed,
}

#[derive(Clone, Copy)]
enum JobOutcome {
    Completed,
    Failed,
}

struct TestWorkerConnection {
    messages: mpsc::UnboundedReceiver<ServerMessage>,
    forwarder: TcpForwarder,
    _flush: WriterFlush,
    reader: JoinSet<()>,
}

impl TestWorkerConnection {
    async fn wait_until_reader_ends(&mut self) {
        while let Some(ended) = self.reader.join_next().await {
            if let Err(error) = ended
                && error.is_panic()
            {
                std::panic::resume_unwind(error.into_panic());
            }
        }
    }
}

struct TcpForwarder {
    proto_url: String,
    stop: Arc<Notify>,
    forwarding: JoinSet<Option<(TcpStream, TcpStream)>>,
    open_sockets: Option<(TcpStream, TcpStream)>,
}

impl TcpForwarder {
    async fn start(server_url: &str) -> Self {
        let server_address = server_url
            .trim_start_matches("ws://")
            .split('/')
            .next()
            .unwrap()
            .to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let stop = Arc::new(Notify::new());
        let stopped = Arc::clone(&stop);
        let mut forwarding = JoinSet::new();
        let proto_url = server_url.replace(&server_address, &address);
        forwarding.spawn(async move {
            let (mut worker, _) = listener.accept().await.unwrap();
            let mut server = TcpStream::connect(server_address).await.unwrap();
            tokio::select! {
                _ = tokio::io::copy_bidirectional(&mut worker, &mut server) => None,
                () = stopped.notified() => Some((worker, server)),
            }
        });
        Self {
            proto_url,
            stop,
            forwarding,
            open_sockets: None,
        }
    }

    async fn stop_forwarding_both_directions(&mut self) {
        self.stop.notify_one();
        if let Some(stopped) = self.forwarding.join_next().await {
            self.open_sockets = stopped.unwrap();
        }
    }
}

struct ServerRestartState {
    db: TestDatabase,
    evaluation: EvaluationId,
    project: ProjectId,
    secret_path: String,
    _secret_file: NamedTempFile,
    nar_upload_dir: Arc<TempDir>,
    log_storage: Arc<InMemoryLogStorage>,
    _upstream_cache: FakeCacheServer,
}

struct RunningServer {
    shutdown: Shutdown,
    scheduler: Arc<Scheduler>,
    proto_url: String,
    runtime: ServerRuntime,
}

impl ServerRestartState {
    async fn create() -> Self {
        let upstream_cache = FakeCacheServer::start().await.unwrap();
        let (secret_file, secret_path) = testing::secret_file();
        let evaluation = EvaluationId::now_v7();
        let db = seed_scheduler_test_database(evaluation, &secret_path, &upstream_cache.url, 2)
            .await
            .unwrap();
        Self {
            project: db.project_of(evaluation).await,
            db,
            evaluation,
            secret_path,
            _secret_file: secret_file,
            nar_upload_dir: Arc::new(TempDir::new().unwrap()),
            log_storage: Arc::default(),
            _upstream_cache: upstream_cache,
        }
    }

    async fn start_server(&self) -> RunningServer {
        let runtime = build_counted_runtime().unwrap();
        let database = PgConnectOptions::new().database(self.db.name());
        let secret_path = self.secret_path.clone();
        let nar_upload_dir = Arc::clone(&self.nar_upload_dir);
        let log_storage = Arc::clone(&self.log_storage);
        let (shutdown, scheduler, proto_url) = runtime
            .handle()
            .spawn(async move {
                let pool = PgPoolOptions::new().connect_with(database).await.unwrap();
                let state = build_test_server_state(
                    &SqlxPostgresConnector::from_sqlx_postgres_pool(pool),
                    secret_path,
                    NonZeroUsize::new(4).unwrap(),
                    &nar_upload_dir,
                    log_storage,
                )
                .unwrap();
                let (scheduler, proto_url) = start_worker_server(&state).await.unwrap();
                (state.shutdown.clone(), scheduler, proto_url)
            })
            .await
            .unwrap();
        RunningServer {
            shutdown,
            scheduler,
            proto_url,
            runtime,
        }
    }

    async fn reconnect_worker_and_replay(
        &self,
        writer: &ReconnectingWriter,
        server: &RunningServer,
        running: Option<String>,
    ) -> TestWorkerConnection {
        let capabilities = GradientCapabilities {
            eval: true,
            network: true,
            ..Default::default()
        };
        let spec = worker_connection_settings(self.project, EVAL_WORKER_ID.into(), capabilities);
        let forwarder = TcpForwarder::start(&server.proto_url).await;
        let mut connection = ProtoConnection::open(&forwarder.proto_url).await.unwrap();
        perform_handshake(&mut connection, spec.id, spec.tokens, spec.capabilities)
            .await
            .unwrap();
        let assignments = running
            .into_iter()
            .map(|assignment_id| RunningAssignment {
                assignment_id,
                kind: JobKind::Flake,
            })
            .collect();
        connection
            .send(ClientMessage::RunningJobs { assignments })
            .await
            .unwrap();

        let (session, mut reader, flush) = connection.split();
        let (received_messages, messages) = mpsc::unbounded_channel();
        let acknowledged = writer.clone();
        let mut reader_tasks = JoinSet::new();
        reader_tasks.spawn(async move {
            while let Some(message) = reader.recv().await {
                if let ServerMessage::JobUpdateAcknowledged { update_number, .. } = &message {
                    assert!(acknowledged.remove_acknowledged_job_update(*update_number));
                }
                drop(received_messages.send(message));
            }
            acknowledged.detach();
        });
        writer.attach(session).await.unwrap();
        TestWorkerConnection {
            messages,
            forwarder,
            _flush: flush,
            reader: reader_tasks,
        }
    }

    async fn wait_until_save_waits_for_lock(&self) {
        let waiting = "SELECT pid::text FROM pg_stat_activity \
                       WHERE datname = current_database() AND wait_event_type = 'Lock'";
        while self.db.texts(waiting).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn rename_schema_to_fail_queries(&self) {
        self.db
            .execute("ALTER SCHEMA public RENAME TO hidden_public")
            .await;
    }

    async fn restore_schema_name(&self) {
        self.db
            .execute("ALTER SCHEMA hidden_public RENAME TO public")
            .await;
    }

    async fn lock_tables(&self, tables: &str, mode: &str) -> DatabaseTransaction {
        let lock = self.db.connection().begin().await.unwrap();
        lock.execute_unprepared(&format!("LOCK TABLE {tables} IN {mode} MODE"))
            .await
            .unwrap();
        lock
    }

    async fn evaluation(&self) -> evaluation::Model {
        self.db
            .find::<evaluation::Entity>(self.evaluation)
            .await
            .unwrap()
    }

    async fn wait_until_status(&self, status: EvaluationStatus) {
        while self.evaluation().await.status != status {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_until_evaluation_job_ends(&self) -> EvaluationStatus {
        loop {
            let status = self.evaluation().await.status;
            if !matches!(
                status,
                EvaluationStatus::Queued
                    | EvaluationStatus::Fetching
                    | EvaluationStatus::EvaluatingFlake
                    | EvaluationStatus::EvaluatingDerivation
            ) {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

async fn claim_evaluation(
    writer: &ReconnectingWriter,
    messages: &mut mpsc::UnboundedReceiver<ServerMessage>,
) -> (String, String) {
    writer
        .send(ClientMessage::JobLimit {
            kind: JobKind::Flake,
            limit: 1,
        })
        .await
        .unwrap();
    loop {
        let message = messages.recv().await.expect("the server is up");
        let ServerMessage::AssignJob {
            job_id,
            assignment_id,
            ..
        } = message
        else {
            continue;
        };
        let accepted = ClientMessage::AssignJobResponse {
            job_id: job_id.clone(),
            accepted: true,
            reason: None,
            endpoint: None,
            job_limit_exceeded: false,
        };
        writer.send(accepted).await.unwrap();
        return (job_id, assignment_id);
    }
}

fn fetch_result() -> JobUpdateKind {
    JobUpdateKind::FetchResult {
        flake_source: Some(FLAKE_SOURCE.to_owned()),
        flake_generated: false,
        nix_channel_pins: Vec::new(),
    }
}

struct CrashRecoveryTestSetup {
    test: ServerRestartState,
    server: RunningServer,
    writer: ReconnectingWriter,
    connection: TestWorkerConnection,
    job_id: String,
    assignment_id: String,
    derivations: Vec<DiscoveredDerivation>,
}

impl CrashRecoveryTestSetup {
    async fn with_claimed_evaluation() -> Self {
        let test = ServerRestartState::create().await;
        let server = test.start_server().await;
        let writer = ReconnectingWriter::new();
        let mut connection = test
            .reconnect_worker_and_replay(&writer, &server, None)
            .await;
        let (job_id, assignment_id) = tokio::time::timeout(
            DEADLINE,
            claim_evaluation(&writer, &mut connection.messages),
        )
        .await
        .expect("the worker gets the evaluation");
        let graph = make_synthetic_derivation_graph(
            1,
            &TestGraphShape {
                chain_derivation_count: 4,
                wide_layer_count: 2,
                derivation_count: 12,
            },
        );
        Self {
            test,
            server,
            writer,
            connection,
            job_id,
            assignment_id,
            derivations: graph.derivations,
        }
    }

    async fn with_saved_results(saved_result_count: usize) -> Self {
        let setup = Self::with_claimed_evaluation().await;
        setup.send_updates(evaluation_status_updates()).await;
        setup
            .send_updates(setup.results(0..saved_result_count))
            .await;
        tokio::time::timeout(DEADLINE, async {
            setup
                .test
                .wait_until_status(EvaluationStatus::EvaluatingDerivation)
                .await;
            setup
                .writer
                .wait_for_all_results_acknowledged(&setup.job_id)
                .await;
        })
        .await
        .expect("the server saves the first results");
        setup
    }

    fn results(&self, range: Range<usize>) -> Vec<JobUpdateKind> {
        self.derivations[range]
            .iter()
            .map(|derivation| JobUpdateKind::EvalResult {
                derivations: vec![derivation.clone()],
                warnings: Vec::new(),
                errors: Vec::new(),
            })
            .collect()
    }

    async fn send_updates(&self, updates: Vec<JobUpdateKind>) {
        for update in updates {
            self.writer
                .send_job_update_until_acknowledged(
                    &self.job_id,
                    self.assignment_id.clone(),
                    update,
                )
                .await
                .unwrap();
        }
    }

    async fn send_final_report(&self, outcome: JobOutcome) {
        let (job_id, assignment_id) = (self.job_id.clone(), self.assignment_id.clone());
        let report = match outcome {
            JobOutcome::Completed => ClientMessage::JobCompleted {
                job_id,
                assignment_id,
                spans: Vec::new(),
                elapsed_ms: 0,
            },
            JobOutcome::Failed => ClientMessage::JobFailed {
                job_id,
                assignment_id,
                error: "the evaluator stopped".to_owned(),
                kind: BuildFailureKind::Permanent,
                missing_paths: Vec::new(),
                spans: Vec::new(),
                elapsed_ms: 0,
                metrics: None,
            },
        };
        self.writer.send(report).await.unwrap();
    }

    async fn wait_until_server_reads_messages(&mut self) {
        let update = ClientMessage::JobUpdate {
            job_id: JOB_ID_NOT_HELD_BY_SESSION.to_owned(),
            assignment_id: self.assignment_id.clone(),
            update: JobUpdateKind::Fetching,
            update_number: u64::MAX,
        };
        self.writer.send(update).await.unwrap();
        let refused = async {
            while !matches!(
                self.connection.messages.recv().await.expect("the session stays"),
                ServerMessage::AbortJob { job_id, .. } if job_id == JOB_ID_NOT_HELD_BY_SESSION
            ) {}
        };
        tokio::time::timeout(DEADLINE, refused)
            .await
            .expect("the server reads the messages");
        self.writer.remove_job_messages(JOB_ID_NOT_HELD_BY_SESSION);
    }

    async fn wait_until_update_acknowledged(&mut self) {
        let acknowledged = async {
            while !matches!(
                self.connection
                    .messages
                    .recv()
                    .await
                    .expect("the session stays"),
                ServerMessage::JobUpdateAcknowledged { .. }
            ) {}
        };
        tokio::time::timeout(DEADLINE, acknowledged)
            .await
            .expect("the server acknowledges the update");
    }

    async fn fail_result_save_and_wait_for_close(
        &mut self,
        locked_tables: &str,
        unsaved_results: Range<usize>,
        outcome: JobOutcome,
    ) {
        let lock = self
            .test
            .lock_tables(locked_tables, "ACCESS EXCLUSIVE")
            .await;
        self.send_updates(self.results(unsaved_results)).await;
        self.send_final_report(outcome).await;
        self.wait_until_server_reads_messages().await;
        tokio::time::timeout(DEADLINE, self.test.wait_until_save_waits_for_lock())
            .await
            .expect("the server saves a result");
        self.test.rename_schema_to_fail_queries().await;
        lock.rollback().await.unwrap();
        self.wait_until_server_closes_session().await;
        self.test.restore_schema_name().await;
    }

    async fn wait_until_server_closes_session(&mut self) {
        tokio::time::timeout(DEADLINE, self.connection.wait_until_reader_ends())
            .await
            .expect("the server closes the session");
    }

    async fn lose_connection(&mut self) {
        self.connection
            .forwarder
            .stop_forwarding_both_directions()
            .await;
        self.connection.reader.abort_all();
        self.connection.wait_until_reader_ends().await;
        self.writer.detach();
    }

    async fn crash_and_restart_server(&mut self) {
        let restarted = self.test.start_server();
        let crashed = std::mem::replace(&mut self.server, restarted.await);
        drop(crashed.runtime);
        self.wait_until_server_closes_session().await;
    }

    async fn reconnect(&mut self) {
        self.connection = self
            .test
            .reconnect_worker_and_replay(
                &self.writer,
                &self.server,
                Some(self.assignment_id.clone()),
            )
            .await;
    }

    async fn abort_evaluation(&self) {
        let evaluation = self.test.evaluation().await;
        self.server
            .scheduler
            .abort_evaluation(evaluation, None)
            .await;
        assert_eq!(
            self.test.evaluation().await.status,
            EvaluationStatus::Aborted
        );
    }

    async fn wait_until_final_report_saved(&self, assignment_id: &str) {
        let report = format!(
            "SELECT id::text FROM dispatched_job \
             WHERE id = '{assignment_id}' AND worker_elapsed_ms IS NOT NULL"
        );
        let saved = async {
            while self.test.db.texts(&report).await.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(DEADLINE, saved)
            .await
            .expect("the server saves the final report");
    }

    async fn wait_until_dispatch_row_closes(&self) {
        let open_rows = "SELECT id::text FROM dispatched_job WHERE finished_at IS NULL";
        let closed = async {
            while !self.test.db.texts(open_rows).await.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(DEADLINE, closed)
            .await
            .expect("the dispatch row closes");
    }

    async fn check_all_results_saved_with_outcome(mut self, outcome: JobOutcome) {
        let status = tokio::time::timeout(DEADLINE, self.test.wait_until_evaluation_job_ends())
            .await
            .expect("the evaluation job ends");
        let ended_as_reported = match outcome {
            JobOutcome::Completed => {
                matches!(
                    status,
                    EvaluationStatus::Building | EvaluationStatus::Waiting
                )
            }
            JobOutcome::Failed => status == EvaluationStatus::Failed,
        };
        let messages = self
            .test
            .db
            .texts("SELECT message FROM evaluation_message")
            .await;
        assert!(ended_as_reported, "{status:?} {messages:?}");
        assert_eq!(
            self.test.evaluation().await.flake_source.as_deref(),
            Some(FLAKE_SOURCE)
        );
        assert_eq!(
            self.test.db.entry_points(self.test.evaluation).await.len(),
            self.derivations.len()
        );
        for derivation in &self.derivations {
            self.test.db.derivation(&derivation.drv_path).await;
        }
        self.wait_until_dispatch_row_closes().await;
        while let Ok(message) = self.connection.messages.try_recv() {
            assert!(
                !matches!(message, ServerMessage::AssignJob { .. }),
                "{message:?}"
            );
        }
        self.finish().await;
    }

    async fn check_evaluation_stays_aborted(mut self) {
        self.wait_until_dispatch_row_closes().await;
        self.wait_until_server_reads_messages().await;
        assert_eq!(
            self.test.evaluation().await.status,
            EvaluationStatus::Aborted
        );
        self.finish().await;
    }

    async fn finish(mut self) {
        let shutdown = &self.server.shutdown;
        let stopped = shutdown.cancel_and_drain(DEADLINE).await;
        assert!(stopped, "the server stops");
        drop(self.server.runtime);
        tokio::time::timeout(DEADLINE, self.connection.wait_until_reader_ends())
            .await
            .expect("the connection ends");
        self.test.db.finish().await;
    }
}

fn evaluation_status_updates() -> Vec<JobUpdateKind> {
    vec![
        JobUpdateKind::Fetching,
        fetch_result(),
        JobUpdateKind::EvaluatingFlake,
        JobUpdateKind::EvaluatingDerivations,
    ]
}

async fn check_evaluation_recovers_after_save_limit(saved_update_count: usize, loss: SessionLoss) {
    let mut setup = CrashRecoveryTestSetup::with_claimed_evaluation().await;
    let mut updates = evaluation_status_updates();
    let small_update_count = updates.len();
    updates.extend(setup.results(0..setup.derivations.len()));
    let not_saved = updates.split_off(saved_update_count);
    setup.send_updates(updates).await;
    let status = [
        EvaluationStatus::Queued,
        EvaluationStatus::Fetching,
        EvaluationStatus::Fetching,
        EvaluationStatus::EvaluatingFlake,
        EvaluationStatus::EvaluatingDerivation,
    ][saved_update_count];
    tokio::time::timeout(DEADLINE, setup.test.wait_until_status(status))
        .await
        .expect("the server saves the first updates");

    match loss {
        SessionLoss::ServerRestart => {
            let mut locked_tables = TABLES_WRITTEN_BY_RESULT_SAVE.to_owned();
            if saved_update_count < small_update_count {
                locked_tables.push_str(", evaluation");
            }
            let lock = setup.test.lock_tables(&locked_tables, "SHARE").await;
            setup.send_updates(not_saved).await;
            setup.send_final_report(JobOutcome::Completed).await;
            tokio::time::timeout(DEADLINE, setup.test.wait_until_save_waits_for_lock())
                .await
                .expect("the server saves an update");
            setup.crash_and_restart_server().await;
            lock.rollback().await.unwrap();
            assert!(
                setup
                    .test
                    .db
                    .entry_points(setup.test.evaluation)
                    .await
                    .is_empty()
            );
        }
        SessionLoss::ConnectionClosed => {
            let forwarder = &mut setup.connection.forwarder;
            forwarder.stop_forwarding_both_directions().await;
            setup.send_updates(not_saved).await;
            setup.send_final_report(JobOutcome::Completed).await;
            setup.lose_connection().await;
        }
    }
    setup.reconnect().await;
    setup
        .check_all_results_saved_with_outcome(JobOutcome::Completed)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_crash_loses_no_sent_evaluation_results() {
    check_evaluation_recovers_after_save_limit(4, SessionLoss::ServerRestart).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn server_crash_before_saving_status_update_loses_nothing() {
    check_evaluation_recovers_after_save_limit(0, SessionLoss::ServerRestart).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_between_fetching_status_and_fetch_result_loses_nothing() {
    check_evaluation_recovers_after_save_limit(1, SessionLoss::ServerRestart).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn connection_close_before_status_save_loses_no_evaluation_results() {
    check_evaluation_recovers_after_save_limit(0, SessionLoss::ConnectionClosed).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reconnect_after_close_between_fetching_status_and_fetch_result_saves_updates() {
    check_evaluation_recovers_after_save_limit(1, SessionLoss::ConnectionClosed).await;
}

async fn check_failed_save_with_received_final_report(
    saved_result_count: usize,
    locked_tables: &str,
    outcome: JobOutcome,
) {
    let mut setup = CrashRecoveryTestSetup::with_saved_results(saved_result_count).await;
    let unsaved_results = saved_result_count..setup.derivations.len();
    setup
        .fail_result_save_and_wait_for_close(locked_tables, unsaved_results, outcome)
        .await;
    setup.reconnect().await;
    setup.check_all_results_saved_with_outcome(outcome).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn completed_report_after_failed_result_save_waits_for_resent_results() {
    check_failed_save_with_received_final_report(
        6,
        TABLES_READ_BEFORE_RESULT_SAVE,
        JobOutcome::Completed,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_report_after_failed_result_save_waits_for_resent_results() {
    check_failed_save_with_received_final_report(
        6,
        TABLES_READ_BEFORE_RESULT_SAVE,
        JobOutcome::Failed,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn resent_results_after_failed_graph_write_complete_the_evaluation() {
    check_failed_save_with_received_final_report(
        0,
        TABLES_WRITTEN_BY_RESULT_SAVE,
        JobOutcome::Completed,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_result_save_before_the_final_report_loses_nothing() {
    let mut setup = CrashRecoveryTestSetup::with_saved_results(6).await;
    setup.test.rename_schema_to_fail_queries().await;
    setup.send_updates(setup.results(6..7)).await;
    setup.wait_until_server_closes_session().await;
    setup.test.restore_schema_name().await;
    let writer = setup.writer.clone();
    let not_sent = setup.results(7..12);
    setup.reconnect().await;
    setup.send_updates(not_sent).await;
    writer
        .wait_for_all_results_acknowledged(&setup.job_id)
        .await;
    setup.send_final_report(JobOutcome::Completed).await;
    setup
        .check_all_results_saved_with_outcome(JobOutcome::Completed)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn evaluation_starts_again_after_failed_save_when_worker_dropped_the_job() {
    let mut setup = CrashRecoveryTestSetup::with_saved_results(0).await;
    setup
        .fail_result_save_and_wait_for_close(
            TABLES_READ_BEFORE_RESULT_SAVE,
            0..12,
            JobOutcome::Completed,
        )
        .await;
    setup.writer.remove_job_messages(&setup.job_id);
    setup.connection = setup
        .test
        .reconnect_worker_and_replay(&setup.writer, &setup.server, None)
        .await;
    let (job_id, assignment_id) = tokio::time::timeout(
        DEADLINE,
        claim_evaluation(&setup.writer, &mut setup.connection.messages),
    )
    .await
    .expect("the server assigns the evaluation again");
    assert_eq!(job_id, setup.job_id);
    assert_ne!(assignment_id, setup.assignment_id);
    setup.assignment_id = assignment_id;
    setup.send_updates(evaluation_status_updates()).await;
    setup.send_updates(setup.results(0..12)).await;
    setup.send_final_report(JobOutcome::Completed).await;
    setup
        .check_all_results_saved_with_outcome(JobOutcome::Completed)
        .await;
}

async fn check_crash_between_last_save_and_final_report(outcome: JobOutcome) {
    let mut setup = CrashRecoveryTestSetup::with_saved_results(12).await;
    let forwarder = &mut setup.connection.forwarder;
    forwarder.stop_forwarding_both_directions().await;
    setup.send_final_report(outcome).await;
    setup.lose_connection().await;
    setup.crash_and_restart_server().await;
    setup.reconnect().await;
    setup.check_all_results_saved_with_outcome(outcome).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn server_crash_between_last_save_and_completed_report_completes_after_reconnect() {
    check_crash_between_last_save_and_final_report(JobOutcome::Completed).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn server_crash_between_last_save_and_failed_report_fails_after_reconnect() {
    check_crash_between_last_save_and_final_report(JobOutcome::Failed).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn connection_loss_with_all_reports_waiting_on_the_server_loses_nothing() {
    let mut setup = CrashRecoveryTestSetup::with_saved_results(0).await;
    let lock = setup
        .test
        .lock_tables(TABLES_WRITTEN_BY_RESULT_SAVE, "SHARE")
        .await;
    setup.send_updates(setup.results(0..12)).await;
    setup.send_final_report(JobOutcome::Completed).await;
    setup.wait_until_server_reads_messages().await;
    setup.lose_connection().await;
    let release_lock = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        lock.rollback().await.unwrap();
    };
    tokio::join!(setup.reconnect(), release_lock);
    setup
        .check_all_results_saved_with_outcome(JobOutcome::Completed)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn server_crash_with_all_reports_received_but_not_saved_loses_nothing() {
    let mut setup = CrashRecoveryTestSetup::with_saved_results(0).await;
    let lock = setup
        .test
        .lock_tables(TABLES_WRITTEN_BY_RESULT_SAVE, "SHARE")
        .await;
    setup.send_updates(setup.results(0..12)).await;
    setup.send_final_report(JobOutcome::Completed).await;
    setup.wait_until_server_reads_messages().await;
    tokio::time::timeout(DEADLINE, setup.test.wait_until_save_waits_for_lock())
        .await
        .expect("the server saves a result");
    setup.crash_and_restart_server().await;
    lock.rollback().await.unwrap();
    let saved_results = setup.test.db.entry_points(setup.test.evaluation).await;
    assert!(saved_results.is_empty());
    setup.reconnect().await;
    setup
        .check_all_results_saved_with_outcome(JobOutcome::Completed)
        .await;
}

async fn check_resent_final_report_changes_nothing(loss: SessionLoss) {
    let mut setup = CrashRecoveryTestSetup::with_saved_results(12).await;
    setup.send_final_report(JobOutcome::Completed).await;
    tokio::time::timeout(DEADLINE, setup.test.wait_until_evaluation_job_ends())
        .await
        .expect("the evaluation job ends");
    setup.wait_until_dispatch_row_closes().await;
    match loss {
        SessionLoss::ServerRestart => setup.crash_and_restart_server().await,
        SessionLoss::ConnectionClosed => setup.lose_connection().await,
    }
    setup.reconnect().await;
    setup.wait_until_server_reads_messages().await;
    setup
        .check_all_results_saved_with_outcome(JobOutcome::Completed)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn resent_completed_report_after_server_crash_changes_nothing() {
    check_resent_final_report_changes_nothing(SessionLoss::ServerRestart).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn resent_completed_report_after_connection_loss_changes_nothing() {
    check_resent_final_report_changes_nothing(SessionLoss::ConnectionClosed).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn abort_after_failed_result_save_ends_the_evaluation() {
    let mut setup = CrashRecoveryTestSetup::with_saved_results(6).await;
    setup
        .fail_result_save_and_wait_for_close(
            TABLES_READ_BEFORE_RESULT_SAVE,
            6..12,
            JobOutcome::Completed,
        )
        .await;
    setup.abort_evaluation().await;
    setup.reconnect().await;
    setup.check_evaluation_stays_aborted().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn abort_with_all_reports_waiting_on_the_server_ends_the_evaluation() {
    let mut setup = CrashRecoveryTestSetup::with_saved_results(0).await;
    let lock = setup
        .test
        .lock_tables(TABLES_WRITTEN_BY_RESULT_SAVE, "SHARE")
        .await;
    setup.send_updates(setup.results(0..12)).await;
    setup.send_final_report(JobOutcome::Completed).await;
    setup.wait_until_server_reads_messages().await;
    setup.abort_evaluation().await;
    lock.rollback().await.unwrap();
    setup.check_evaluation_stays_aborted().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn abort_between_server_crash_and_reconnect_ends_the_evaluation() {
    let mut setup = CrashRecoveryTestSetup::with_saved_results(12).await;
    setup.lose_connection().await;
    setup.send_final_report(JobOutcome::Completed).await;
    setup.crash_and_restart_server().await;
    setup.abort_evaluation().await;
    setup.reconnect().await;
    setup.check_evaluation_stays_aborted().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_evaluation_marks_update_processed() {
    let mut setup = CrashRecoveryTestSetup::with_claimed_evaluation().await;
    setup
        .test
        .db
        .execute("ALTER TABLE evaluation ADD CHECK (flake_source IS NULL)")
        .await;
    setup.send_updates(vec![fetch_result()]).await;
    setup.wait_until_update_acknowledged().await;

    assert_eq!(
        setup.test.evaluation().await.status,
        EvaluationStatus::Failed
    );
    let messages = setup
        .test
        .db
        .texts("SELECT message FROM evaluation_message")
        .await;
    assert!(
        messages
            .iter()
            .any(|message| message.contains("on two tries")),
        "{messages:?}"
    );

    setup.send_final_report(JobOutcome::Completed).await;
    setup.wait_until_dispatch_row_closes().await;
    assert_eq!(
        setup.test.evaluation().await.status,
        EvaluationStatus::Failed
    );
    setup.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn evaluation_continues_when_input_sources_cannot_be_saved() {
    let mut setup = CrashRecoveryTestSetup::with_claimed_evaluation().await;
    setup
        .test
        .db
        .execute("ALTER TABLE task_flake_input_source RENAME TO hidden_input_source")
        .await;
    let input_sources = JobUpdateKind::InputSources {
        sources: Vec::new(),
    };
    setup.send_updates(vec![input_sources]).await;
    setup.wait_until_update_acknowledged().await;

    setup.send_updates(evaluation_status_updates()).await;
    setup.send_updates(setup.results(0..12)).await;
    setup.send_final_report(JobOutcome::Completed).await;
    setup
        .check_all_results_saved_with_outcome(JobOutcome::Completed)
        .await;
}
