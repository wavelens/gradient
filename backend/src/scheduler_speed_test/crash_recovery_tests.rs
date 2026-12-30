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
use gradient_worker_client::connection::ProtoConnection;
use gradient_worker_client::connection::handshake::perform_handshake;
use gradient_worker_client::connection::reconnecting::ReconnectingWriter;
use sea_orm::sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sea_orm::{ConnectionTrait, SqlxPostgresConnector, TransactionTrait};
use tempfile::{NamedTempFile, TempDir};
use tokio::sync::mpsc;

use super::fake_binary_cache::FakeCacheServer;
use super::server::{
    EVAL_WORKER_ID, build_test_server_state, seed_scheduler_test_database, start_worker_server,
    worker_connection_settings,
};
use super::server_heap_allocator::{ServerRuntime, build_counted_runtime};
use super::workload::{TestGraphShape, make_synthetic_derivation_graph};

const DEADLINE: Duration = Duration::from_secs(60);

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
    ) -> mpsc::UnboundedReceiver<ServerMessage> {
        let capabilities = GradientCapabilities {
            eval: true,
            network: true,
            ..Default::default()
        };
        let spec = worker_connection_settings(self.project, EVAL_WORKER_ID.into(), capabilities);
        let mut connection = ProtoConnection::open(&server.proto_url).await.unwrap();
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

        let (session, mut reader, _flush) = connection.split();
        let (other_messages, received) = mpsc::unbounded_channel();
        let acknowledged = writer.clone();
        #[expect(
            clippy::disallowed_methods,
            reason = "test harness, no shutdown tracker"
        )]
        tokio::spawn(async move {
            while let Some(message) = reader.recv().await {
                match message {
                    ServerMessage::EvalResultAcknowledged { result_number, .. } => {
                        assert!(acknowledged.acknowledge_result(result_number));
                    }
                    other => drop(other_messages.send(other)),
                }
            }
            acknowledged.detach();
        });
        writer.attach(session).await.unwrap();
        received
    }

    async fn wait_until_result_save_waits_for_lock(&self) {
        let waiting = "SELECT pid::text FROM pg_stat_activity \
                       WHERE datname = current_database() AND wait_event_type = 'Lock'";
        while self.db.texts(waiting).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_until_evaluation_job_ends(&self) -> EvaluationStatus {
        loop {
            let status = self
                .db
                .find::<evaluation::Entity>(self.evaluation)
                .await
                .unwrap()
                .status;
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

#[tokio::test(flavor = "multi_thread")]
async fn a_server_crash_loses_no_sent_evaluation_results() {
    let test = ServerRestartState::create().await;
    let crashing_server = test.start_server().await;
    let writer = ReconnectingWriter::new();
    let mut messages = test
        .reconnect_worker_and_replay(&writer, &crashing_server, None)
        .await;
    let (job_id, assignment_id) =
        tokio::time::timeout(DEADLINE, claim_evaluation(&writer, &mut messages))
            .await
            .expect("the worker gets the evaluation");
    let update = |update| ClientMessage::JobUpdate {
        job_id: job_id.clone(),
        assignment_id: assignment_id.clone(),
        update,
    };
    for progress in [
        JobUpdateKind::Fetching,
        JobUpdateKind::EvaluatingFlake,
        JobUpdateKind::EvaluatingDerivations,
    ] {
        writer.send(update(progress)).await.unwrap();
    }

    let table_lock = test.db.connection().begin().await.unwrap();
    table_lock
        .execute_unprepared("LOCK TABLE derivation, entry_point IN SHARE MODE")
        .await
        .unwrap();
    let graph = make_synthetic_derivation_graph(
        1,
        &TestGraphShape {
            chain_derivation_count: 4,
            wide_layer_count: 2,
            derivation_count: 12,
        },
    );
    for derivation in &graph.derivations {
        let result = update(JobUpdateKind::EvalResult {
            derivations: vec![derivation.clone()],
            warnings: Vec::new(),
            errors: Vec::new(),
            result_number: writer.next_result_number(),
        });
        writer
            .send_until_acknowledged(&job_id, result)
            .await
            .unwrap();
    }
    let completed = ClientMessage::JobCompleted {
        job_id: job_id.clone(),
        assignment_id: assignment_id.clone(),
        spans: vec![],
        elapsed_ms: 0,
    };
    writer.send(completed).await.unwrap();
    tokio::time::timeout(DEADLINE, test.wait_until_result_save_waits_for_lock())
        .await
        .expect("the server saves a result");

    let session = writer.current_session().expect("the worker is connected");
    drop(crashing_server.runtime);
    tokio::time::timeout(DEADLINE, writer.lost(session))
        .await
        .expect("the worker notices the crash");
    table_lock.rollback().await.unwrap();
    assert!(test.db.entry_points(test.evaluation).await.is_empty());

    let server = test.start_server().await;
    let mut messages = test
        .reconnect_worker_and_replay(&writer, &server, Some(assignment_id))
        .await;
    let status = tokio::time::timeout(DEADLINE, test.wait_until_evaluation_job_ends())
        .await
        .expect("the evaluation job ends");
    assert_eq!(status, EvaluationStatus::Building);
    assert_eq!(
        test.db.entry_points(test.evaluation).await.len(),
        graph.derivations.len()
    );
    for derivation in &graph.derivations {
        test.db.derivation(&derivation.drv_path).await;
    }
    while let Ok(message) = messages.try_recv() {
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
