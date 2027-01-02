/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use gradient_core::ServerState;
use gradient_entity::cache_upstream::CacheUpstreamKind;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::project_cache::CacheSubscriptionMode;
use gradient_entity::worker_registration;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::shape::shape;
use gradient_graph::{Graph, testing};
use gradient_scheduler::Scheduler;
use gradient_storage::LogStorage;
use gradient_test_support::log_storage::NoopLogStorage;
use gradient_test_support::state::TestState;
use gradient_types::ids::{CacheId, CacheUpstreamId, EvaluationId, ProjectId};
use gradient_types::secret::SecretString;
use gradient_wire::messages::GradientCapabilities;
use gradient_worker_client::testing::PeerSpec;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use sha2::Digest;
use tempfile::{NamedTempFile, TempDir};

use super::evaluation::TransactionCountingConnection;
use super::fake_binary_cache::FakeCacheServer;
use super::server_heap_allocator::{ServerRuntime, build_counted_runtime};

const TEST_WORKER_TOKEN: &str = "scheduler-speed-test-worker-token";
pub(crate) const EVAL_WORKER_ID: &str = "speed-test-eval-worker";

pub(crate) fn build_worker_id(index: usize) -> String {
    format!("speed-test-build-worker-{index}")
}

pub(crate) struct SpeedTestServer {
    pub db: TestDatabase,
    pub state: Arc<ServerState>,
    pub proto_url: String,
    pub evaluation: EvaluationId,
    pub counting_connection: TransactionCountingConnection,
    project: ProjectId,
    cache_signing_key_secret_file: NamedTempFile,
    nar_upload_dir: TempDir,
    runtime: ServerRuntime,
    pub upstream_cache: FakeCacheServer,
}

impl SpeedTestServer {
    pub async fn start(build_worker_count: usize) -> anyhow::Result<Self> {
        let upstream_cache = FakeCacheServer::start().await?;
        let runtime = build_counted_runtime()?;
        let mut server = runtime
            .handle()
            .spawn(Self::start_on_current_runtime(
                upstream_cache,
                build_worker_count,
            ))
            .await??;
        server.runtime = runtime;
        Ok(server)
    }

    async fn start_on_current_runtime(
        upstream_cache: FakeCacheServer,
        build_worker_count: usize,
    ) -> anyhow::Result<Self> {
        let (cache_signing_key_secret_file, secret_path) = testing::secret_file();
        let evaluation = EvaluationId::now_v7();
        let db = seed_scheduler_test_database(
            evaluation,
            &secret_path,
            &upstream_cache.url,
            build_worker_count,
        )
        .await?;
        let connection_limit = NonZeroUsize::new(4 * build_worker_count.max(1)).expect("non-zero");
        let project = db.project_of(evaluation).await;
        let nar_upload_dir = TempDir::new()?;
        let state = build_test_server_state(
            &db.connection(),
            secret_path,
            connection_limit,
            &nar_upload_dir,
            Arc::new(NoopLogStorage),
        )?;
        let (_, proto_url) = start_worker_server(&state).await?;
        let counting_connection = TransactionCountingConnection::connect(db.name()).await?;
        Ok(Self {
            db,
            state,
            proto_url,
            evaluation,
            counting_connection,
            project,
            cache_signing_key_secret_file,
            nar_upload_dir,
            runtime: ServerRuntime::default(),
            upstream_cache,
        })
    }

    pub fn worker_connection_settings(
        &self,
        worker_id: String,
        capabilities: GradientCapabilities,
        max_concurrent_builds: u32,
    ) -> PeerSpec {
        PeerSpec {
            max_concurrent_builds,
            ..worker_connection_settings(self.project, worker_id, capabilities)
        }
    }

    pub async fn stop(self) {
        let budget = Duration::from_secs(10);
        let drained = self.state.shutdown.cancel_and_drain(budget).await;
        assert!(
            drained,
            "the server's background tasks did not stop within {budget:?}"
        );
        self.db.finish().await;
        drop((self.cache_signing_key_secret_file, self.nar_upload_dir));
    }
}

pub(crate) fn worker_connection_settings(
    project: ProjectId,
    worker_id: String,
    capabilities: GradientCapabilities,
) -> PeerSpec {
    PeerSpec {
        id: worker_id,
        tokens: vec![(
            project.to_string(),
            SecretString::new(TEST_WORKER_TOKEN.to_owned()),
        )],
        capabilities,
        ..PeerSpec::default()
    }
}

pub(crate) fn build_test_server_state(
    connection: &DatabaseConnection,
    secret_path: String,
    connection_limit: NonZeroUsize,
    nar_upload_dir: &TempDir,
    log_storage: Arc<dyn LogStorage>,
) -> anyhow::Result<Arc<ServerState>> {
    Ok(TestState::new()
        .worker_db(connection.clone())
        .web_db(connection.clone())
        .cache_db(connection.clone())
        .cli(|cli| {
            cli.secrets.crypt_file = secret_path;
            cli.proto.max_connections_per_ip = connection_limit;
            cli.proto.max_connections = connection_limit;
        })
        .config(|config| {
            config.proto.discoverable = true;
            config.outbound.allowed_non_public_network_targets = vec!["127.0.0.0/8".into()];
        })
        .nar_storage(gradient_storage::NarStore::local(nar_upload_dir.path())?)
        .log_storage(log_storage)
        .graph(Graph::new())
        .build())
}

pub(crate) async fn seed_scheduler_test_database(
    evaluation: EvaluationId,
    secret_path: &str,
    upstream_cache_url: &str,
    build_worker_count: usize,
) -> anyhow::Result<TestDatabase> {
    let mut seeded = shape()
        .evaluation(evaluation)
        .evaluation_status(EvaluationStatus::Queued)
        .repository("https://example.invalid/repo")
        .into_cache(CacheId::now_v7())
        .keyed(testing::signing_key(secret_path))
        .upstream(
            CacheUpstreamId::now_v7(),
            upstream_cache_url,
            "fake-upstream-1:key",
            CacheUpstreamKind::Http,
            CacheSubscriptionMode::ReadOnly,
            true,
        )
        .worker_registration(EVAL_WORKER_ID);
    for index in 0..build_worker_count {
        seeded = seeded.worker_registration(&build_worker_id(index));
    }
    let db = seeded.into_database().await;
    let token_hash = hex::encode(sha2::Sha256::digest(TEST_WORKER_TOKEN.as_bytes()));
    worker_registration::Entity::update_many()
        .col_expr(
            worker_registration::Column::TokenHash,
            Expr::value(token_hash),
        )
        .filter(worker_registration::Column::WorkerId.like("speed-test-%"))
        .exec(&db.connection())
        .await?;
    Ok(db)
}

pub(crate) async fn start_worker_server(
    state: &Arc<ServerState>,
) -> anyhow::Result<(Arc<Scheduler>, String)> {
    state
        .shutdown
        .supervise_now(state.graph.child_spec(state.db()))
        .await
        .map_err(anyhow::Error::msg)?;
    let scheduler = Arc::new(Scheduler::new(Arc::clone(state)));
    scheduler.start();
    let sessions = gradient_proto::SessionsHandle::new();
    state
        .shutdown
        .supervise_now(sessions.child_spec(Arc::clone(&scheduler)))
        .await
        .map_err(anyhow::Error::msg)?;
    let router = gradient_web::create_router_with_scheduler(
        Arc::clone(state),
        Arc::clone(&scheduler),
        sessions,
        Arc::new(gradient_wire::ProtoLimiter::new(
            state.config.proto.max_connections.get(),
        )),
    )
    .context("the router builds")?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let listener = axum::serve::ListenerExt::tap_io(listener, |stream| {
        gradient_util::net::disable_nagle(stream);
    });
    let stopped = state.shutdown.token();
    state.shutdown.spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(stopped.cancelled_owned())
        .await
    });
    Ok((scheduler, format!("ws://{address}/proto")))
}
