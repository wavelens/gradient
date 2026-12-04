/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub mod build_logs;
pub mod cache_creation_limit;
pub mod extensions;
pub mod login_provider;
pub mod state_root;
pub mod upstream;
pub mod upstream_source;

pub use cache_creation_limit::{CacheCreationLimit, NoCacheCreationLimit};
pub use extensions::ServerExtensions;
pub use gradient_graph::Graph;
pub use gradient_pool::{WorkerJob, WorkerJobPolicy};
pub use login_provider::{
    AuthorizeRequest, CodeExchange, ExternalIdentity, LoginMethods, LoginProvider, LoginRefusal,
};
pub use state_root::{
    AppState, BUILD_PROGRESS_TTL, EVAL_PROGRESS_TTL, EvalMemberThunks, InstanceMemory,
    LAST_USED_STAMP_INTERVAL, ServerState, build_progress, build_status_counts, eval_member_thunks,
    eval_progress, last_used_stamps,
};

use gradient_db::server_instance::{
    LockedServerInstance, ServerInstanceRow, register_server_instance,
    wait_for_previous_release_to_stop,
};
use gradient_db::{
    CacheDb, DbMemory, Wakeups, WebDb, WorkerDb,
    connection::{connect_cache_db, connect_db, connect_web_db},
};
use gradient_notify::EmailService;
use gradient_state::load_and_apply_state;
use gradient_storage::{FileLogStorage, S3LogStorage};
use gradient_storage::{HotNarCache, NarStore};
use gradient_types::*;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use gradient_util::http_validation::{
    InvalidAdminAllowListEntryError, UserUrlDestinationAllowlist,
};
use gradient_util::shutdown::Shutdown;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum InitError {
    #[error("missing required secret files (--secrets-crypt-file / --secrets-jwt-file)")]
    MissingSecrets,
    #[error("invalid network config: {0}")]
    NetworkConfig(String),
    #[error("database connection failed: {0}")]
    Database(#[source] anyhow::Error),
    #[error("web database pool failed: {0}")]
    WebDatabase(#[source] anyhow::Error),
    #[error("cache database pool failed: {0}")]
    CacheDatabase(#[source] anyhow::Error),
    #[error("failed to load state configuration: {0}")]
    StateLoad(String),
    #[error("log storage init failed: {0}")]
    LogStorage(#[source] anyhow::Error),
    #[error("http client build failed: {0}")]
    HttpClient(#[source] anyhow::Error),
    #[error("GRADIENT_OUTBOUND_ALLOWED_NON_PUBLIC_NETWORK_TARGETS: {0}")]
    InvalidAdminNetworkAllowlistEntry(#[source] InvalidAdminAllowListEntryError),
    #[error("failed to load encryption key file: {0}")]
    EncryptionKeyFile(#[source] anyhow::Error),
    #[error("failed to load JWT secret: {0}")]
    JwtSecret(#[source] anyhow::Error),
    #[error("failed to load SCIM token: {0}")]
    ScimToken(#[source] anyhow::Error),
    #[error("email service init failed: {0}")]
    Email(#[source] anyhow::Error),
    #[error("S3 NAR storage error: {0}")]
    S3Storage(String),
    #[error("local NAR storage error: {0}")]
    LocalStorage(String),
    #[error("Failed to register the server instance: {0}")]
    InstanceRegistrationFailed(#[source] anyhow::Error),
    #[error("Failed to listen for Postgres notifications: {0}")]
    PostgresNotifyListener(#[source] anyhow::Error),
}

pub struct ServerStateWithLock {
    pub state: Arc<ServerState>,
    pub server_instance: Arc<LockedServerInstance>,
}

struct ValidatedStartupSettings {
    admin_configured_endpoint_http_client: reqwest::Client,
    jwt_secret: SecretString,
    secrets_fingerprint: String,
    email: Arc<dyn gradient_notify::EmailSender>,
    nar_storage: NarStore,
    log_storage: Arc<dyn gradient_storage::LogStorage>,
}

pub fn build_user_url_destination_allowlist_from_config(
    config: &RuntimeConfig,
) -> Result<UserUrlDestinationAllowlist, InitError> {
    let allowlist =
        UserUrlDestinationAllowlist::parse(&config.outbound.allowed_non_public_network_targets)
            .map_err(InitError::InvalidAdminNetworkAllowlistEntry)?;
    let gitea_app_host = config.gitea_app.as_ref().and_then(|app| {
        url::Url::parse(&app.instance_base_url)
            .ok()?
            .host_str()
            .map(str::to_owned)
    });

    Ok(match gitea_app_host {
        Some(host) => allowlist.with_added_allowed_host_or_ip(&host),
        None => allowlist,
    })
}

pub fn build_http_client_for_user_supplied_urls_from_runtime_config_and_set_as_process_git_client(
    config: &RuntimeConfig,
) -> Result<HttpClientForUserSuppliedUrls, InitError> {
    let client = HttpClientForUserSuppliedUrls::new(
        build_user_url_destination_allowlist_from_config(config)?,
    )
    .map_err(|e| InitError::HttpClient(e.into()))?;
    gradient_sources::set_default_git_http_client(client.clone());
    gradient_sources::register_git_transports_once();
    Ok(client)
}

async fn load_and_check_secret_files_and_external_endpoints_before_database(
    cli: &Cli,
) -> Result<ValidatedStartupSettings, InitError> {
    let crypt_key = gradient_types::input::load_secret_bytes(&cli.secrets.crypt_file)
        .map_err(InitError::EncryptionKeyFile)?;
    let jwt_secret =
        gradient_types::input::load_secret(&cli.secrets.jwt_file).map_err(InitError::JwtSecret)?;
    let secrets_fingerprint = secrets_fingerprint(&crypt_key, &jwt_secret);

    let local_log_storage = FileLogStorage::new(&cli.server.base_dir)
        .await
        .map_err(InitError::LogStorage)?;

    let admin_configured_endpoint_http_client =
        gradient_util::http::build_client().map_err(|e| InitError::HttpClient(e.into()))?;

    let email_service = EmailService::new(cli.email_config())
        .await
        .map_err(InitError::Email)?;

    let nar_storage = if let Some(s3) = cli.s3_config() {
        let secret = match s3.secret_access_key_file.as_deref() {
            Some(path) => Some(
                std::fs::read_to_string(path)
                    .map_err(|e| {
                        InitError::S3Storage(format!(
                            "failed to read S3 secret access key file '{path}': {e}"
                        ))
                    })?
                    .trim()
                    .to_string(),
            ),
            None => None,
        };

        let store = NarStore::s3(
            &s3.bucket,
            &s3.region,
            s3.endpoint.as_deref(),
            s3.access_key_id.as_deref(),
            secret.as_deref(),
            &s3.prefix,
            s3.virtual_hosted_style,
            gradient_storage::S3Timeouts {
                no_progress_timeout: s3.no_progress_timeout,
                max_retries: s3.max_retries,
                retry_timeout: s3.retry_timeout,
            },
        )
        .map_err(|e| InitError::S3Storage(e.to_string()))?;

        store.ping().await.map_err(|e| {
            InitError::S3Storage(format!("bucket '{}' unreachable: {e:#}", s3.bucket))
        })?;

        tracing::info!(
            bucket = %s3.bucket,
            access_key_id = ?s3.access_key_id.as_deref(),
            secret_loaded = secret.is_some(),
            "NAR storage: S3",
        );
        store
    } else {
        let store = NarStore::local(&cli.server.base_dir)
            .map_err(|e| InitError::LocalStorage(e.to_string()))?;
        tracing::info!(path = %cli.server.base_dir.display(), "NAR storage: local");
        store
    };

    let nar_storage = nar_storage.with_hot_cache(HotNarCache::new(
        cli.nar.hot_cache_bytes,
        cli.nar.small_bytes,
    ));

    let log_storage: Arc<dyn gradient_storage::LogStorage> = if cli.s3_config().is_some() {
        tracing::info!("Log storage: S3 (with local cache)");
        Arc::new(S3LogStorage::new(
            local_log_storage,
            nar_storage.inner(),
            nar_storage.prefix(),
        ))
    } else {
        Arc::new(local_log_storage)
    };

    Ok(ValidatedStartupSettings {
        admin_configured_endpoint_http_client,
        jwt_secret,
        secrets_fingerprint,
        email: Arc::new(email_service),
        nar_storage,
        log_storage,
    })
}

fn secrets_fingerprint(crypt_key: &SecretBytes, jwt_secret: &SecretString) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(crypt_key.expose());
    hasher.update([0]);
    hasher.update(jwt_secret.expose().as_bytes());
    hex::encode(&hasher.finalize()[..16])
}

fn read_host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_owned())
        .unwrap_or_else(|_| "unknown".to_owned())
}

fn storage_identity(cli: &Cli, host_name: &str) -> String {
    match cli.s3_config() {
        Some(s3) => format!(
            "s3:{}/{}/{}",
            s3.endpoint.as_deref().unwrap_or("aws"),
            s3.bucket,
            s3.prefix
        ),
        None => format!("local:{host_name}:{}", cli.server.base_dir.display()),
    }
}

pub async fn init_state(
    cli: Cli,
    effective_options: Vec<gradient_types::cli::EffectiveConfigOption>,
    extensions: ServerExtensions,
) -> Result<ServerStateWithLock, InitError> {
    if cli.secrets.crypt_file.is_empty() || cli.secrets.jwt_file.is_empty() {
        return Err(InitError::MissingSecrets);
    }

    tracing::info!(
        ip = %cli.server.listen_addr,
        port = cli.server.port,
        state_file = ?cli.state.file,
        "Starting Gradient server bootstrap",
    );

    let config = Arc::new(RuntimeConfig {
        effective_options,
        ..RuntimeConfig::from_cli(&cli).map_err(|e| InitError::NetworkConfig(e.to_string()))?
    });
    let user_supplied_url_http_client =
        build_http_client_for_user_supplied_urls_from_runtime_config_and_set_as_process_git_client(
            &config,
        )?;
    let ValidatedStartupSettings {
        admin_configured_endpoint_http_client,
        jwt_secret,
        secrets_fingerprint,
        email,
        nar_storage,
        log_storage,
    } = load_and_check_secret_files_and_external_endpoints_before_database(&cli).await?;

    let db = connect_db(&cli).await.map_err(InitError::Database)?;
    let web_db = connect_web_db(&cli).await.map_err(InitError::WebDatabase)?;
    let cache_db = connect_cache_db(&cli)
        .await
        .map_err(InitError::CacheDatabase)?;

    let shutdown = Shutdown::new();
    let host_name = read_host_name();
    wait_for_previous_release_to_stop(
        &db,
        std::time::Duration::from_secs(cli.metrics.worker_sample_interval_secs.get())
            .saturating_mul(4),
    )
    .await
    .map_err(InitError::InstanceRegistrationFailed)?;
    let server_instance = register_server_instance(
        &db,
        ServerInstanceRow {
            storage_identity: storage_identity(&cli, &host_name),
            host_name,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            secrets_fingerprint,
        },
        &shutdown,
    )
    .await
    .map_err(InitError::InstanceRegistrationFailed)?;
    let postgres_notify = gradient_db::notifications::Listener::connect_and_listen(
        db.get_postgres_connection_pool(),
        &shutdown,
    )
    .await
    .map_err(InitError::PostgresNotifyListener)?;

    let state_transitions = load_and_apply_state(
        &db,
        cli.state.file.as_deref(),
        &cli.secrets.crypt_file,
        &cli.server.credentials_dir,
        cli.state.delete,
        cli.email.enable,
        user_supplied_url_http_client.allowlist(),
    )
    .await
    .map_err(|e| InitError::StateLoad(e.to_string()))?;

    if let Some(max) = cli.eval.keep_evaluations_max() {
        let capped = ETask::update_many()
            .col_expr(CTask::KeepEvaluations, Expr::value(max))
            .filter(CTask::KeepEvaluations.gt(max))
            .exec(&db)
            .await
            .map_err(|e| InitError::Database(e.into()))?
            .rows_affected;
        if capped > 0 {
            tracing::info!(max, count = capped, "Capped keep_evaluations on tasks");
        }
    }

    let upstream_query_concurrency = config.cache.upstream_query_concurrency.get();
    let nar_downloads = config.nar.max_concurrent_downloads.get();
    let upload_limits = gradient_storage::admission::Limits {
        concurrency: config.upload.concurrency.get(),
        bytes: config.upload.bytes_budget.get(),
    };

    let state = Arc::new(ServerState {
        worker_db: WorkerDb::new(db),
        web_db: WebDb::new(web_db),
        cache_db: CacheDb::new(cache_db),
        config,
        log_storage,
        email,
        nar_storage,
        admin_configured_endpoint_http_client,
        user_supplied_url_http_client,
        git_host: gradient_git_host::GitHostRegistry::with_builtin(),
        shutdown,
        server_instance_id: server_instance.id(),
        jwt_secret,
        started_at: chrono::Utc::now(),
        events: gradient_types::EventBus::default(),
        wake: Wakeups {
            postgres_notify,
            ..Default::default()
        },
        graph: Graph::new(),
        extensions,
        memory: InstanceMemory {
            db: DbMemory::default(),
            last_used_stamps: last_used_stamps(),
            cache_traffic: gradient_db::metrics::cache_traffic::CacheTraffic::shared(),
            build_progress: build_progress(),
            eval_progress: eval_progress(),
            eval_member_thunks: eval_member_thunks(),
            build_status_counts: build_status_counts(),
            github_app_page_url: Default::default(),
            manifest_state: Default::default(),
            pending_credentials: Default::default(),
            upstream_query: Arc::new(tokio::sync::Semaphore::new(upstream_query_concurrency)),
            nar_downloads: Arc::new(tokio::sync::Semaphore::new(nar_downloads)),
            upload_admission: gradient_storage::admission::UploadAdmission::new(upload_limits),
        },
    });
    gradient_db::status::emit_transition_effects(&state.db(), &state_transitions)
        .await
        .map_err(|e| InitError::Database(e.into()))?;

    Ok(ServerStateWithLock {
        state,
        server_instance,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_missing_secret_file_fails_init_state_before_database_connection() {
        let mut cli = gradient_test_support::cli::test_cli();
        cli.secrets.crypt_file = "/nonexistent/gradient-crypt".into();
        cli.database.url = Some("postgres://127.0.0.1:1/unreachable".into());
        let Err(error) = init_state(cli, Vec::new(), ServerExtensions::default()).await else {
            panic!("bootstrap fails");
        };
        assert!(matches!(error, InitError::EncryptionKeyFile(_)), "{error}");
    }
}
