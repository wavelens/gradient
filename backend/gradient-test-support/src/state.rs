/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::cli::test_cli;
use crate::fakes::email::InMemoryEmailSender;
use crate::log_storage::NoopLogStorage;
use axum_test::TestServer;
use chrono::{DateTime, Utc};
use gradient_core::{InstanceMemory, ServerExtensions, ServerState};
use gradient_db::caches::binary_cache_lookup::BinaryCacheLookup;
use gradient_db::{CacheDb, WebDb, WorkerDb};
use gradient_entity::StorePathMapping;
use gradient_fixtures::mock::empty_db;
use gradient_graph::Graph;
use gradient_notify::EmailSender;
use gradient_storage::{LogStorage, NarStore};
use gradient_types::{Cli, RuntimeConfig, SecretString};
use gradient_util::download_limit::DownloadLimit;
use gradient_util::per_key_open_slot_limit::OpenSlotLimitPerKey;
use gradient_util::shutdown::Shutdown;
use gradient_util::upload_progress::UploadBodyReadLimit;
use sea_orm::DatabaseConnection;
use std::sync::Arc;

pub const TEST_JWT_SECRET: &str = "test-jwt-secret";

type ConfigChange = Box<dyn FnOnce(&mut RuntimeConfig)>;

pub struct TestState {
    cli: Cli,
    config_changes: Vec<ConfigChange>,
    web_db: DatabaseConnection,
    cache_db: DatabaseConnection,
    worker_db: DatabaseConnection,
    visitor_db: Option<DatabaseConnection>,
    nar_storage: Option<NarStore>,
    log_storage: Arc<dyn LogStorage>,
    email: Arc<dyn EmailSender>,
    graph: Option<Arc<Graph>>,
    started_at: Option<DateTime<Utc>>,
    extensions: ServerExtensions,
}

impl Default for TestState {
    fn default() -> Self {
        Self {
            cli: test_cli(),
            config_changes: Vec::new(),
            web_db: empty_db(),
            cache_db: empty_db(),
            worker_db: empty_db(),
            visitor_db: None,
            nar_storage: None,
            log_storage: Arc::new(NoopLogStorage),
            email: Arc::new(InMemoryEmailSender::new()),
            graph: None,
            started_at: None,
            extensions: ServerExtensions::default(),
        }
    }
}

impl TestState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn web_db(mut self, db: DatabaseConnection) -> Self {
        self.web_db = db;
        self
    }

    pub fn cache_db(mut self, db: DatabaseConnection) -> Self {
        self.cache_db = db;
        self
    }

    pub fn worker_db(mut self, db: DatabaseConnection) -> Self {
        self.worker_db = db;
        self
    }

    pub fn visitor_db(mut self, db: DatabaseConnection) -> Self {
        self.visitor_db = Some(db);
        self
    }

    pub fn cli(mut self, change: impl FnOnce(&mut Cli)) -> Self {
        change(&mut self.cli);
        self
    }

    pub fn config(mut self, change: impl FnOnce(&mut RuntimeConfig) + 'static) -> Self {
        self.config_changes.push(Box::new(change));
        self
    }

    pub fn nar_storage(mut self, nar_storage: NarStore) -> Self {
        self.nar_storage = Some(nar_storage);
        self
    }

    pub fn log_storage(mut self, log_storage: Arc<dyn LogStorage>) -> Self {
        self.log_storage = log_storage;
        self
    }

    pub fn email(mut self, email: Arc<dyn EmailSender>) -> Self {
        self.email = email;
        self
    }

    pub fn graph(mut self, graph: Arc<Graph>) -> Self {
        self.graph = Some(graph);
        self
    }

    pub fn started_at(mut self, at: DateTime<Utc>) -> Self {
        self.started_at = Some(at);
        self
    }

    pub fn login_provider(mut self, provider: Arc<dyn gradient_core::LoginProvider>) -> Self {
        self.extensions.login_providers.push(provider);
        self
    }

    pub fn store_path_mapping(mut self, mapping: Arc<dyn StorePathMapping>) -> Self {
        self.extensions.store_path_mapping = mapping;
        self
    }

    pub fn worker_job_policy(mut self, policy: Arc<dyn gradient_core::WorkerJobPolicy>) -> Self {
        self.extensions.worker_job_policy = policy;
        self
    }

    pub fn cache_creation_limit(
        mut self,
        limit: Arc<dyn gradient_core::CacheCreationLimit>,
    ) -> Self {
        self.extensions.cache_creation_limit = limit;
        self
    }

    pub fn build(self) -> Arc<ServerState> {
        let mut config = RuntimeConfig::from_cli(&self.cli).expect("valid test config");
        for change in self.config_changes {
            change(&mut config);
        }
        let nar_storage = self.nar_storage.unwrap_or_else(|| {
            NarStore::local(&config.server.base_dir).expect("create test NarStore")
        });

        let user_supplied_url_http_client =
            gradient_core::build_http_client_for_user_supplied_urls_from_runtime_config_and_set_as_process_git_client(&config)
                .expect("build test HTTP client for user-supplied URLs");
        let shutdown = Shutdown::new();
        let binary_cache_lookup = Arc::new(BinaryCacheLookup::new(
            &shutdown,
            config.database.visitor_max_connections,
        ));
        Arc::new(ServerState {
            visitor_db: WebDb::new(self.visitor_db.unwrap_or_else(|| self.web_db.clone())),
            web_db: WebDb::new(self.web_db),
            cache_db: CacheDb::new(self.cache_db),
            worker_db: WorkerDb::new(self.worker_db),
            config: Arc::new(config),
            log_storage: self.log_storage,
            email: self.email,
            nar_storage,
            admin_configured_endpoint_http_client: gradient_util::http::build_client()
                .expect("build test HTTP client"),
            user_supplied_url_http_client,
            git_host: gradient_git_host::GitHostRegistry::with_builtin(),
            shutdown: shutdown.clone(),
            server_instance_id: gradient_types::ServerInstanceId::now_v7(),
            jwt_secret: SecretString::new(TEST_JWT_SECRET.to_string()),
            started_at: self.started_at.unwrap_or_else(Utc::now),
            events: gradient_types::EventBus::default(),
            wake: Default::default(),
            graph: self.graph.unwrap_or_else(Graph::stub),
            extensions: self.extensions,
            memory: InstanceMemory {
                db: Default::default(),
                binary_cache_lookup,
                last_used_stamps: gradient_core::last_used_stamps(),
                cache_traffic: gradient_db::metrics::cache_traffic::CacheTraffic::shared(),
                build_progress: gradient_core::build_progress(),
                eval_progress: gradient_core::eval_progress(),
                eval_member_thunks: gradient_core::eval_member_thunks(),
                build_status_counts: gradient_core::build_status_counts(),
                building_dependency_counts: gradient_core::building_dependency_counts(),
                cache_traffic_series: gradient_core::cache_traffic_series(),
                observed_counts: Default::default(),
                flake_nix_presence: gradient_core::flake_nix_presence(),
                github_app_page_url: Default::default(),
                manifest_state: Default::default(),
                pending_credentials: Default::default(),
                upstream_query: Arc::new(gradient_core::upstream::UpstreamQueryLimits::new(
                    32, 128,
                )),
                cache_query_tasks: Arc::new(tokio::sync::Semaphore::new(64)),
                cache_client_query_permits: Arc::new(tokio::sync::Semaphore::new(32)),
                nar_downloads: Arc::new(tokio::sync::Semaphore::new(16)),
                cache_nar_downloads: Arc::new(tokio::sync::Semaphore::new(8)),
                nar_batch_permits: Arc::new(tokio::sync::Semaphore::new(32)),
                file_downloads: Arc::new(DownloadLimit::new(16)),
                dependency_closure_permits: Arc::new(tokio::sync::Semaphore::new(8)),
                upload_body_read_limit: Arc::new(UploadBodyReadLimit::new(16)),
                upload_admission: gradient_storage::admission::UploadAdmission::new(
                    gradient_storage::admission::Limits {
                        concurrency: 16,
                        bytes: u64::MAX,
                    },
                ),
                upload_capacity: Default::default(),
                ssh_build_admission: Arc::new(OpenSlotLimitPerKey::new(
                    gradient_core::state_root::MAX_OPEN_REQUESTS_PER_CALLER,
                )),
                verified_drv_cache: Default::default(),
            },
        })
    }

    pub fn server(self) -> TestServer {
        TestServer::new(gradient_web::create_router(self.build()).expect("router"))
    }
}

pub fn test_state(worker_db: DatabaseConnection) -> Arc<ServerState> {
    TestState::new()
        .visitor_db(worker_db.clone())
        .worker_db(worker_db)
        .build()
}
