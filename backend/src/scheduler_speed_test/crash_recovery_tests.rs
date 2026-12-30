/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use gradient_entity::evaluation::{self, EvaluationStatus};
use gradient_fixtures::database::TestDatabase;
use gradient_graph::testing;
use gradient_types::ids::{EvaluationId, ProjectId};
use gradient_util::shutdown::Shutdown;
use gradient_wire::messages::{
    ClientMessage, GradientCapabilities, JobKind, RunningAssignment, ServerMessage,
};
use gradient_wire::types::JobUpdateKind;
use gradient_worker_client::connection::handshake::perform_handshake;
use gradient_worker_client::connection::reconnecting::ReconnectingWriter;
use gradient_worker_client::connection::{ProtoConnection, WriterFlush};
use sea_orm::sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sea_orm::{ConnectionTrait, SqlxPostgresConnector, TransactionTrait};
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

const DEADLINE: Duration = Duration::from_secs(60);
const FLAKE_SOURCE: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source";

#[derive(Clone, Copy, PartialEq)]
enum SessionLoss {
    ServerRestart,
    ConnectionClosed,
}

struct TestWorkerConnection {
    messages: mpsc::UnboundedReceiver<ServerMessage>,
    forwarder: TcpForwarder,
    flush: WriterFlush,
    _reader: JoinSet<()>,
}

struct TcpForwarder {
    proto_url: String,
    stopped: Arc<Notify>,
    _copies: JoinSet<()>,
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
        let stopped = Arc::new(Notify::new());
        let stop = Arc::clone(&stopped);
        let mut copies = JoinSet::new();
        let proto_url = server_url.replace(&server_address, &address);
        copies.spawn(async move {
            let (worker, _) = listener.accept().await.unwrap();
            let server = TcpStream::connect(server_address).await.unwrap();
            let (mut from_worker, mut to_worker) = worker.into_split();
            let (mut from_server, mut to_server) = server.into_split();
            let forward_to_server = async {
                tokio::select! {
                    _ = tokio::io::copy(&mut from_worker, &mut to_server) => {}
                    () = stop.notified() => std::future::pending().await,
                }
            };
            tokio::select! {
                () = forward_to_server => {}
                _ = tokio::io::copy(&mut from_server, &mut to_worker) => {}
            }
        });
        Self {
            proto_url,
            stopped,
            _copies: copies,
        }
    }

    fn stop_forwarding_to_server(&self) {
        self.stopped.notify_one();
    }
}

struct ServerRestartState {
    db: TestDatabase,
    evaluation: EvaluationId,
    project: ProjectId,
    secret_path: String,
    _secret_file: NamedTempFile,
    nar_upload_dir: Arc<TempDir>,
    _upstream_cache: FakeCacheServer,
}

struct RunningServer {
    shutdown: Shutdown,
    proto_url: String,
    runtime: ServerRuntime,
}

impl ServerRestartState {
    async fn create() -> Self {
        let upstream_cache = FakeCacheServer::start().await.unwrap();
        let (secret_file, secret_path) = testing::secret_file();
        let evaluation = EvaluationId::now_v7();
        let db = seed_scheduler_test_database(evaluation, &secret_path, &upstream_cache.url, 0)
            .await
            .unwrap();
        Self {
            project: db.project_of(evaluation).await,
            db,
            evaluation,
            secret_path,
            _secret_file: secret_file,
            nar_upload_dir: Arc::new(TempDir::new().unwrap()),
            _upstream_cache: upstream_cache,
        }
    }

    async fn start_server(&self) -> RunningServer {
        let runtime = build_counted_runtime().unwrap();
        let database = PgConnectOptions::new().database(self.db.name());
        let secret_path = self.secret_path.clone();
        let nar_upload_dir = Arc::clone(&self.nar_upload_dir);
        let (shutdown, proto_url) = runtime
            .handle()
            .spawn(async move {
                let pool = PgPoolOptions::new().connect_with(database).await.unwrap();
                let state = build_test_server_state(
                    &SqlxPostgresConnector::from_sqlx_postgres_pool(pool),
                    secret_path,
                    NonZeroUsize::new(4).unwrap(),
                    &nar_upload_dir,
                )
                .unwrap();
                let proto_url = start_worker_server(&state).await.unwrap();
                (state.shutdown.clone(), proto_url)
            })
            .await
            .unwrap();
        RunningServer {
            shutdown,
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
        let mut reader_task = JoinSet::new();
        reader_task.spawn(async move {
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
            flush,
            _reader: reader_task,
        }
    }

    async fn wait_until_save_waits_for_lock(&self) {
        let waiting = "SELECT pid::text FROM pg_stat_activity \
                       WHERE datname = current_database() AND wait_event_type = 'Lock'";
        while self.db.texts(waiting).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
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

async fn check_evaluation_recovers_after_save_limit(saved_update_count: usize, loss: SessionLoss) {
    let test = ServerRestartState::create().await;
    let mut server = test.start_server().await;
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
    let mut updates = vec![
        JobUpdateKind::Fetching,
        fetch_result(),
        JobUpdateKind::EvaluatingFlake,
        JobUpdateKind::EvaluatingDerivations,
    ];
    let small_update_count = updates.len();
    updates.extend(
        graph
            .derivations
            .iter()
            .map(|derivation| JobUpdateKind::EvalResult {
                derivations: vec![derivation.clone()],
                warnings: Vec::new(),
                errors: Vec::new(),
            }),
    );
    let not_saved = updates.split_off(saved_update_count);
    let send = async |update: JobUpdateKind| {
        writer
            .send_job_update_until_acknowledged(&job_id, assignment_id.clone(), update)
            .await
            .unwrap();
    };
    for update in updates {
        send(update).await;
    }
    let status = [
        EvaluationStatus::Queued,
        EvaluationStatus::Fetching,
        EvaluationStatus::Fetching,
        EvaluationStatus::EvaluatingFlake,
        EvaluationStatus::EvaluatingDerivation,
    ][saved_update_count];
    tokio::time::timeout(DEADLINE, test.wait_until_status(status))
        .await
        .expect("the server saves the first updates");

    let table_lock = test.db.connection().begin().await.unwrap();
    match loss {
        SessionLoss::ServerRestart => {
            let mut locked_tables = String::from("derivation, entry_point");
            if saved_update_count < small_update_count {
                locked_tables.push_str(", evaluation");
            }
            table_lock
                .execute_unprepared(&format!("LOCK TABLE {locked_tables} IN SHARE MODE"))
                .await
                .unwrap();
        }
        SessionLoss::ConnectionClosed => connection.forwarder.stop_forwarding_to_server(),
    }
    for update in not_saved {
        send(update).await;
    }
    let completed = ClientMessage::JobCompleted {
        job_id: job_id.clone(),
        assignment_id: assignment_id.clone(),
        spans: vec![],
        elapsed_ms: 0,
    };
    writer.send(completed).await.unwrap();

    let session = writer.current_session().expect("the worker is connected");
    match loss {
        SessionLoss::ServerRestart => {
            tokio::time::timeout(DEADLINE, test.wait_until_save_waits_for_lock())
                .await
                .expect("the server saves an update");
            drop(server.runtime);
            tokio::time::timeout(DEADLINE, writer.lost(session))
                .await
                .expect("the worker notices the crash");
            table_lock.rollback().await.unwrap();
            assert!(test.db.entry_points(test.evaluation).await.is_empty());
            server = test.start_server().await;
        }
        SessionLoss::ConnectionClosed => {
            connection.flush.close();
            writer.detach();
        }
    }
    let mut connection = test
        .reconnect_worker_and_replay(&writer, &server, Some(assignment_id))
        .await;

    let status = tokio::time::timeout(DEADLINE, test.wait_until_evaluation_job_ends())
        .await
        .expect("the evaluation job ends");
    assert_eq!(status, EvaluationStatus::Building);
    assert_eq!(
        test.evaluation().await.flake_source.as_deref(),
        Some(FLAKE_SOURCE)
    );
    assert_eq!(
        test.db.entry_points(test.evaluation).await.len(),
        graph.derivations.len()
    );
    for derivation in &graph.derivations {
        test.db.derivation(&derivation.drv_path).await;
    }
    while let Ok(message) = connection.messages.try_recv() {
        assert!(
            !matches!(
                message,
                ServerMessage::AbortJob { .. } | ServerMessage::AssignJob { .. }
            ),
            "{message:?}"
        );
    }

    let stopped = server.shutdown.cancel_and_drain(DEADLINE).await;
    assert!(stopped, "the server stops");
    drop(server.runtime);
    test.db.finish().await;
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

#[tokio::test(flavor = "multi_thread")]
async fn failed_evaluation_marks_update_processed() {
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
    test.db
        .connection()
        .execute_unprepared("ALTER TABLE evaluation ADD CHECK (flake_source IS NULL)")
        .await
        .unwrap();

    writer
        .send_job_update_until_acknowledged(&job_id, assignment_id, fetch_result())
        .await
        .unwrap();
    let acknowledged = async {
        while !matches!(
            connection.messages.recv().await.expect("the session stays"),
            ServerMessage::JobUpdateAcknowledged { .. }
        ) {}
    };
    tokio::time::timeout(DEADLINE, acknowledged)
        .await
        .expect("the server acknowledges the update");

    assert_eq!(test.evaluation().await.status, EvaluationStatus::Failed);
    let messages = test
        .db
        .texts("SELECT message FROM evaluation_message")
        .await;
    assert!(
        messages
            .iter()
            .any(|message| message.contains("on two tries")),
        "{messages:?}"
    );

    let stopped = server.shutdown.cancel_and_drain(DEADLINE).await;
    assert!(stopped, "the server stops");
    drop(server.runtime);
    test.db.finish().await;
}
