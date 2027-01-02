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
    OverwrittenAccountFields, VerifiedEmail,
};
pub use state_root::{
    AppState, BUILD_PROGRESS_TTL, EVAL_PROGRESS_TTL, EvalMemberThunks, FlakeNixAnswerCache,
    InstanceMemory, LAST_USED_STAMP_INTERVAL, ServerState, build_progress, build_status_counts,
    building_dependency_counts, cache_traffic_series, eval_member_thunks, eval_progress,
    flake_nix_presence, last_used_stamps,
};

use gradient_db::caches::binary_cache_lookup::BinaryCacheLookup;
use gradient_db::server_instance::{
    LockedServerInstance, ServerInstanceRow, SharedServerSettings,
    load_differing_settings_and_hosts, register_server_instance, store_or_verify_key_hash,
    wait_for_previous_release_to_stop,
};
use gradient_db::{
    CacheDb, DbMemory, Wakeups, WebDb, WorkerDb,
    connection::{connect_cache_db, connect_db, connect_visitor_db, connect_web_db},
};
use gradient_entity::StorePathMapping;
use gradient_entity::server_instance::{Column as CServerInstance, Entity as EServerInstance};
use gradient_notify::EmailService;
use gradient_sources::server_key_columns::{
    check_encrypted_columns, reencrypt_secrets_with_current_key,
};
use gradient_state::load_and_apply_state;
use gradient_storage::nix_store::{GcRootSymlinkDirectory, NixDaemonStore};
use gradient_storage::{FileLogStorage, S3LogStorage};
use gradient_storage::{HotNarCache, NarStore};
use gradient_types::*;
use gradient_util::download_limit::DownloadLimit;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use gradient_util::http_validation::{
    InvalidAdminAllowListEntryError, UserUrlDestinationAllowlist,
};
use gradient_util::per_key_open_slot_limit::OpenSlotLimitPerKey;
use gradient_util::shutdown::Shutdown;
use gradient_util::upload_progress::UploadBodyReadLimit;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum InitError {
    #[error("missing required secret files (--secrets-crypt-file / --secrets-jwt-file)")]
    MissingSecrets,
    #[error("invalid network config: {0}")]
    NetworkConfig(String),
    #[error("invalid settings: {0}")]
    Settings(#[from] gradient_types::ConfigError),
    #[error("database connection failed: {0}")]
    Database(#[source] anyhow::Error),
    #[error("web database pool failed: {0}")]
    WebDatabase(#[source] anyhow::Error),
    #[error("cache database pool failed: {0}")]
    CacheDatabase(#[source] anyhow::Error),
    #[error("Database pool for visitors failed: {0}")]
    VisitorDatabase(#[source] anyhow::Error),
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
    #[error(
        "The encryption key for `secrets.cryptFile` does not match the key from the first use of this database. Secrets in the database don't decrypt with this key. Restore the original key file. To continue with a new key and lose all stored secrets, delete the row in table `first_key_hash`."
    )]
    EncryptionKeyMismatch,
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
    #[error("nix-store NAR storage error: {0}")]
    NixStoreStorage(String),
    #[error("invalid storage settings: {0}")]
    StorageSettings(#[source] StorageSettingsError),
    #[error(
        "NAR storage changed from `{previous}` to `{current}`. Cached paths in `{previous}` remain in the database. Set `storage.backend` back to `{previous}`. Only a switch from `file` to `nix-store` on the same host and base directory can keep those paths."
    )]
    StorageKindChanged {
        previous: NarStoreKind,
        current: NarStoreKind,
    },
    #[error("Failed to register the server instance: {0}")]
    InstanceRegistrationFailed(#[source] anyhow::Error),
    #[error("Failed to check or re-encrypt the stored secrets: {0}")]
    SecretReencryptionFailed(#[source] anyhow::Error),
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
    crypt_key_hash: String,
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
    gradient_sources::initialize_libgit2_once();
    Ok(client)
}

async fn load_and_check_secret_files_and_external_endpoints_before_database(
    cli: &Cli,
    store_path_mapping: &dyn StorePathMapping,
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

    let email_service = EmailService::new(cli.email_config()?)
        .await
        .map_err(InitError::Email)?;

    let nar_storage = match cli.nar_store_kind() {
        NarStoreKind::S3 => {
            let s3 = cli.s3_config().ok_or(InitError::StorageSettings(
                StorageSettingsError::S3KindWithoutBucket,
            ))?;
            create_s3_nar_store(&s3)
                .await?
                .with_hot_cache(HotNarCache::new(
                    cli.nar.hot_cache_bytes,
                    cli.nar.small_bytes,
                ))
        }
        NarStoreKind::File => {
            let store = NarStore::local(&cli.server.base_dir)
                .map_err(|e| InitError::LocalStorage(e.to_string()))?;
            tracing::info!(path = %cli.server.base_dir.display(), "NAR storage: local");
            store.with_hot_cache(HotNarCache::new(
                cli.nar.hot_cache_bytes,
                cli.nar.small_bytes,
            ))
        }
        NarStoreKind::NixStore => {
            let config = cli.nix_store_config().ok_or_else(|| {
                InitError::NixStoreStorage("nix-store NAR storage settings are missing.".to_owned())
            })?;
            open_nix_store(&config, &cli.server.base_dir, store_path_mapping).await?
        }
    };

    let log_storage: Arc<dyn gradient_storage::LogStorage> = match cli.nar_store_kind() {
        NarStoreKind::S3 => {
            tracing::info!("Log storage: S3 (with local cache)");
            Arc::new(S3LogStorage::new(
                local_log_storage,
                nar_storage.inner(),
                nar_storage.prefix(),
            ))
        }
        NarStoreKind::File | NarStoreKind::NixStore => Arc::new(local_log_storage),
    };

    Ok(ValidatedStartupSettings {
        admin_configured_endpoint_http_client,
        jwt_secret,
        secrets_fingerprint,
        crypt_key_hash: crypt_key_hash_hex(&crypt_key),
        email: Arc::new(email_service),
        nar_storage,
        log_storage,
    })
}

async fn create_s3_nar_store(s3: &S3Config) -> Result<NarStore, InitError> {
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

    store
        .ping()
        .await
        .map_err(|e| InitError::S3Storage(format!("bucket '{}' unreachable: {e:#}", s3.bucket)))?;

    tracing::info!(
        bucket = %s3.bucket,
        secret_loaded = secret.is_some(),
        "NAR storage: S3",
    );
    Ok(store)
}

async fn open_nix_store(
    config: &NixStoreConfig,
    base_dir: &std::path::Path,
    store_path_mapping: &dyn StorePathMapping,
) -> Result<NarStore, InitError> {
    if !store_path_mapping.preserves_hashes() {
        return Err(InitError::NixStoreStorage(
            "The nix-store NAR storage keeps store paths under their original hash. Mappings of store paths that rewrite the hash cannot run together with this storage.".to_owned(),
        ));
    }

    let daemon = async {
        let daemon = NixDaemonStore::connect(&config.daemon_socket, config.daemon_max_connections)?;
        daemon.ping().await?;
        anyhow::Ok(daemon)
    }
    .await
    .map_err(|e| {
        InitError::NixStoreStorage(format!(
            "nix-daemon at {} unreachable: {e:#}",
            config.daemon_socket.display()
        ))
    })?;
    let roots = GcRootSymlinkDirectory::open(&config.gcroots_dir, &config.store_dir)
        .map_err(|e| InitError::NixStoreStorage(format!("{e:#}")))?;
    let store = NarStore::nix_store(
        base_dir,
        daemon,
        roots,
        &config.store_dir,
        config.nar_zstd_level,
    )
    .map_err(|e| InitError::NixStoreStorage(format!("{e:#}")))?;

    tracing::info!(
        daemon_socket = %config.daemon_socket.display(),
        gcroots_dir = %config.gcroots_dir.display(),
        store_dir = %config.store_dir.display(),
        "NAR storage: nix-store",
    );
    Ok(store)
}

fn secrets_fingerprint(crypt_key: &SecretBytes, jwt_secret: &SecretString) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(crypt_key.expose());
    hasher.update([0]);
    hasher.update(jwt_secret.expose().as_bytes());
    hex::encode(&hasher.finalize()[..16])
}

fn crypt_key_hash_hex(crypt_key: &SecretBytes) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"gradient encryption key\0");
    hasher.update(crypt_key.expose());
    hex::encode(hasher.finalize())
}

fn read_host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_owned())
        .unwrap_or_else(|_| "unknown".to_owned())
}

fn file_storage_location(cli: &Cli, host_name: &str) -> String {
    format!("{host_name}:{}", cli.server.base_dir.display())
}

fn storage_identity(cli: &Cli, host_name: &str) -> String {
    let location = file_storage_location(cli, host_name);
    match cli.nar_store_kind() {
        NarStoreKind::File => format!("file:{location}"),
        NarStoreKind::S3 => format!(
            "s3:{}/{}/{}",
            cli.s3.endpoint.as_deref().unwrap_or("aws"),
            cli.s3.bucket.as_deref().unwrap_or_default(),
            cli.s3.prefix
        ),
        NarStoreKind::NixStore => format!(
            "nix-store:{location}:{}",
            cli.nix_store.gcroots_dir.display()
        ),
    }
}

fn storage_kind_from_identity(identity: &str) -> Option<(NarStoreKind, &str)> {
    let (kind, location) = identity.split_once(':')?;
    let kind = match kind {
        "file" | "local" => NarStoreKind::File,
        "s3" => NarStoreKind::S3,
        "nix-store" => NarStoreKind::NixStore,
        _ => return None,
    };
    Some((kind, location))
}

async fn check_storage_backend_kind(
    db: &sea_orm::DatabaseConnection,
    cli: &Cli,
    host_name: &str,
) -> Result<(), InitError> {
    let Some(previous) = EServerInstance::find()
        .order_by_desc(CServerInstance::StartedAt)
        .order_by_desc(CServerInstance::Id)
        .one(db)
        .await
        .map_err(|e| InitError::Database(e.into()))?
    else {
        return Ok(());
    };
    let current = cli.nar_store_kind();
    let Some((previous_kind, previous_location)) =
        storage_kind_from_identity(&previous.storage_identity)
    else {
        return Ok(());
    };
    let file_to_nix_store_on_same_base_dir = previous_kind == NarStoreKind::File
        && current == NarStoreKind::NixStore
        && previous_location == file_storage_location(cli, host_name);
    if previous_kind == current || file_to_nix_store_on_same_base_dir {
        return Ok(());
    }

    let has_cached_paths = ECachedPath::find()
        .one(db)
        .await
        .map_err(|e| InitError::Database(e.into()))?
        .is_some();
    if has_cached_paths {
        return Err(InitError::StorageKindChanged {
            previous: previous_kind,
            current,
        });
    }
    Ok(())
}

pub async fn init_state(
    cli: Cli,
    effective_options: Vec<gradient_types::cli::EffectiveConfigOption>,
    extensions: ServerExtensions,
) -> Result<ServerStateWithLock, InitError> {
    if cli.secrets.crypt_file.is_empty() || cli.secrets.jwt_file.is_empty() {
        return Err(InitError::MissingSecrets);
    }
    cli.validate_storage().map_err(InitError::StorageSettings)?;

    tracing::info!(
        ip = %cli.server.listen_addr,
        port = cli.server.port,
        state_file = ?cli.state.file,
        "Starting Gradient server bootstrap",
    );

    let config = Arc::new(RuntimeConfig {
        effective_options,
        ..RuntimeConfig::from_cli(&cli)?
    });
    let user_supplied_url_http_client =
        build_http_client_for_user_supplied_urls_from_runtime_config_and_set_as_process_git_client(
            &config,
        )?;
    let ValidatedStartupSettings {
        admin_configured_endpoint_http_client,
        jwt_secret,
        secrets_fingerprint,
        crypt_key_hash,
        email,
        nar_storage,
        log_storage,
    } = load_and_check_secret_files_and_external_endpoints_before_database(
        &cli,
        extensions.store_path_mapping.as_ref(),
    )
    .await?;

    let db = connect_db(&cli).await.map_err(InitError::Database)?;
    let web_db = connect_web_db(&cli).await.map_err(InitError::WebDatabase)?;
    let cache_db = connect_cache_db(&cli)
        .await
        .map_err(InitError::CacheDatabase)?;
    let visitor_db = connect_visitor_db(&cli)
        .await
        .map_err(InitError::VisitorDatabase)?;

    let shutdown = Shutdown::new();
    let binary_cache_lookup = Arc::new(BinaryCacheLookup::new(
        &shutdown,
        cli.database.visitor_max_connections,
    ));
    let host_name = read_host_name();
    wait_for_previous_release_to_stop(
        &db,
        std::time::Duration::from_secs(cli.metrics.worker_sample_interval_secs.get())
            .saturating_mul(4),
    )
    .await
    .map_err(InitError::InstanceRegistrationFailed)?;
    check_storage_backend_kind(&db, &cli, &host_name).await?;
    if !store_or_verify_key_hash(&db, &crypt_key_hash)
        .await
        .map_err(InitError::Database)?
    {
        return Err(InitError::EncryptionKeyMismatch);
    }
    let state_file_hash = cli
        .state
        .file
        .as_deref()
        .map(gradient_state::state_hash_without_local_worker)
        .transpose()
        .map_err(|e| InitError::StateLoad(e.to_string()))?;
    let shared_settings = SharedServerSettings::from_effective_options(&config.effective_options);
    let server_instance = register_server_instance(
        &db,
        ServerInstanceRow {
            storage_identity: storage_identity(&cli, &host_name),
            host_name: host_name.clone(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            secrets_fingerprint,
            state_file_hash: state_file_hash.clone(),
            shared_database_settings: shared_settings.clone(),
        },
        &shutdown,
    )
    .await
    .map_err(InitError::InstanceRegistrationFailed)?;
    let other_settings =
        load_differing_settings_and_hosts(&db, server_instance.id(), &shared_settings)
            .await
            .map_err(|e| InitError::Database(e.into()))?;
    for (host, settings) in &other_settings {
        tracing::warn!(
            other_host = %host,
            settings = %settings.join(", "),
            "Server instances on the same database operate with different settings on shared data. The latest startup or cleanup can override the values. Use the same values on each server instance."
        );
    }
    if let Some(old_key_file) = &cli.secrets.old_crypt_file {
        reencrypt_secrets_with_current_key(&db, old_key_file, &cli.secrets.crypt_file)
            .await
            .map_err(InitError::SecretReencryptionFailed)?;
    }
    check_encrypted_columns(&db, &cli.secrets.crypt_file)
        .await
        .map_err(InitError::SecretReencryptionFailed)?;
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
        &gradient_state::StateCheckSettings {
            delete_state: cli.state.delete,
            email_enabled: cli.email.enable,
            serve_url: cli.server.serve_url.clone(),
            instance_base_url: cli.gitea_app_config().map(|app| app.instance_base_url),
        },
        &gradient_state::LocalServerState {
            id: server_instance.id(),
            host_name,
            state_file_hash,
        },
        user_supplied_url_http_client.allowlist(),
    )
    .await
    .map_err(|e| InitError::StateLoad(e.to_string()))?;

    let other_max_keep = other_settings
        .iter()
        .flat_map(|(_, settings)| settings)
        .any(|setting| setting == SharedServerSettings::EVAL_MAX_KEEP);
    if other_max_keep {
        tracing::warn!(
            "The number of evaluations that a task keeps did not drop to the maximum. Another running server instance has a different maximum value."
        );
    } else if let Some(max) = cli.eval.keep_evaluations_max() {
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

    let upstream_query = Arc::new(crate::upstream::UpstreamQueryLimits::new(
        config.cache.upstream_query_concurrency.get(),
        config.cache.upstream_http2_query_concurrency.get(),
    ));
    let cache_query_tasks = state_root::cache_query_tasks(config.database.cache_max_connections);
    let nar_downloads = config.nar.max_concurrent_downloads.get();
    let upload_limits = gradient_storage::admission::Limits {
        concurrency: config.upload.concurrency.get(),
        bytes: config.upload.bytes_budget.get(),
    };

    let state = Arc::new(ServerState {
        worker_db: WorkerDb::new(db),
        web_db: WebDb::new(web_db),
        cache_db: CacheDb::new(cache_db),
        visitor_db: WebDb::new(visitor_db),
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
            binary_cache_lookup,
            last_used_stamps: last_used_stamps(),
            cache_traffic: gradient_db::metrics::cache_traffic::CacheTraffic::shared(),
            build_progress: build_progress(),
            eval_progress: eval_progress(),
            eval_member_thunks: eval_member_thunks(),
            build_status_counts: build_status_counts(),
            building_dependency_counts: building_dependency_counts(),
            cache_traffic_series: cache_traffic_series(),
            observed_counts: Default::default(),
            flake_nix_presence: flake_nix_presence(),
            github_app_page_url: Default::default(),
            manifest_state: Default::default(),
            pending_credentials: Default::default(),
            upstream_query,
            cache_client_query_permits: Arc::new(tokio::sync::Semaphore::new(
                cache_query_tasks.available_permits().div_ceil(2),
            )),
            cache_query_tasks,
            nar_downloads: Arc::new(tokio::sync::Semaphore::new(nar_downloads)),
            cache_nar_downloads: Arc::new(tokio::sync::Semaphore::new(nar_downloads.div_ceil(2))),
            nar_batch_permits: Arc::new(tokio::sync::Semaphore::new(
                state_root::SMALL_NAR_GROUPS_IN_MEMORY,
            )),
            file_downloads: Arc::new(DownloadLimit::new(64)),
            dependency_closure_permits: Arc::new(tokio::sync::Semaphore::new(8)),
            upload_body_read_limit: Arc::new(UploadBodyReadLimit::new(64)),
            upload_admission: gradient_storage::admission::UploadAdmission::new(upload_limits),
            upload_capacity: Default::default(),
            ssh_build_admission: Arc::new(OpenSlotLimitPerKey::new(
                state_root::MAX_OPEN_REQUESTS_PER_CALLER,
            )),
            verified_drv_cache: Default::default(),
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

    mod storage {
        use super::*;
        use gradient_entity::server_instance::Model as MServerInstance;
        use gradient_fixtures::shape::shape;
        use sea_orm::{ActiveModelTrait, IntoActiveModel};

        const HOST: &str = "host-a";

        async fn insert_server_instance_row(
            db: &sea_orm::DatabaseConnection,
            storage_identity: String,
            ended_at: Option<chrono::NaiveDateTime>,
        ) {
            MServerInstance {
                id: ServerInstanceId::now_v7(),
                lock_number: 1_000_000,
                started_at: gradient_types::now(),
                ended_at,
                host_name: HOST.into(),
                version: "test".into(),
                storage_identity,
                secrets_fingerprint: "fingerprint".into(),
                state_file_hash: None,
                shared_database_settings: None,
            }
            .into_active_model()
            .insert(db)
            .await
            .expect("the server instance is written");
        }

        #[tokio::test]
        async fn refuses_kind_switch_when_previous_instance_has_no_end() {
            let db = shape().cached_path("hash-a", "a").into_database().await;
            let conn = db.connection();
            let cli = gradient_test_support::cli::test_cli();
            let base_dir = cli.server.base_dir.display().to_string();
            insert_server_instance_row(
                &conn,
                format!("file:{HOST}:{base_dir}"),
                Some(gradient_types::now()),
            )
            .await;
            insert_server_instance_row(&conn, "s3:aws/bucket/".into(), None).await;

            let result = check_storage_backend_kind(&conn, &cli, HOST).await;
            db.finish().await;

            assert!(
                matches!(
                    result,
                    Err(InitError::StorageKindChanged {
                        previous: NarStoreKind::S3,
                        current: NarStoreKind::File,
                    })
                ),
                "{result:?}"
            );
        }

        #[tokio::test]
        async fn refuses_kind_switch_with_cached_paths() {
            let db = shape().cached_path("hash-a", "a").into_database().await;
            let conn = db.connection();
            insert_server_instance_row(&conn, "s3:aws/bucket/".into(), Some(gradient_types::now()))
                .await;
            let cli = gradient_test_support::cli::test_cli();

            let result = check_storage_backend_kind(&conn, &cli, HOST).await;
            db.finish().await;

            assert!(
                matches!(
                    result,
                    Err(InitError::StorageKindChanged {
                        previous: NarStoreKind::S3,
                        current: NarStoreKind::File,
                    })
                ),
                "{result:?}"
            );
        }

        #[tokio::test]
        async fn allows_kind_switch_without_cached_paths() {
            let db = shape().into_database().await;
            let conn = db.connection();
            insert_server_instance_row(&conn, "s3:aws/bucket/".into(), Some(gradient_types::now()))
                .await;
            let cli = gradient_test_support::cli::test_cli();

            let result = check_storage_backend_kind(&conn, &cli, HOST).await;
            db.finish().await;

            assert!(result.is_ok(), "{result:?}");
        }

        #[tokio::test]
        async fn allows_file_to_nix_store_on_same_base_dir() {
            let db = shape().cached_path("hash-a", "a").into_database().await;
            let conn = db.connection();
            let mut cli = gradient_test_support::cli::test_cli();
            let base_dir = cli.server.base_dir.display().to_string();
            insert_server_instance_row(
                &conn,
                format!("local:{HOST}:{base_dir}"),
                Some(gradient_types::now()),
            )
            .await;
            cli.storage.backend = NarStoreKind::NixStore;

            let same_base_dir = check_storage_backend_kind(&conn, &cli, HOST).await;
            insert_server_instance_row(
                &conn,
                format!("file:{HOST}:/elsewhere"),
                Some(gradient_types::now()),
            )
            .await;
            let other_base_dir = check_storage_backend_kind(&conn, &cli, HOST).await;
            db.finish().await;

            assert!(same_base_dir.is_ok(), "{same_base_dir:?}");
            assert!(
                matches!(other_base_dir, Err(InitError::StorageKindChanged { .. })),
                "{other_base_dir:?}"
            );
        }

        #[test]
        fn storage_identity_names_the_kind() {
            let mut cli = gradient_test_support::cli::test_cli();
            cli.server.base_dir = "/var/lib/gradient".into();
            assert_eq!(
                storage_identity(&cli, HOST),
                "file:host-a:/var/lib/gradient"
            );

            cli.storage.backend = NarStoreKind::NixStore;
            assert_eq!(
                storage_identity(&cli, HOST),
                "nix-store:host-a:/var/lib/gradient:/nix/var/nix/gcroots/gradient-server"
            );

            cli.storage.backend = NarStoreKind::S3;
            cli.s3.bucket = Some("bucket".into());
            cli.s3.prefix = "gradient/".into();
            assert_eq!(storage_identity(&cli, HOST), "s3:aws/bucket/gradient/");
        }

        fn nix_store_config_for_test(tmp: &tempfile::TempDir) -> gradient_types::NixStoreConfig {
            let mut cli = gradient_test_support::cli::test_cli();
            cli.storage.backend = NarStoreKind::NixStore;
            gradient_types::NixStoreConfig {
                daemon_socket: tmp.path().join("daemon.sock"),
                gcroots_dir: tmp.path().join("gcroots"),
                store_dir: tmp.path().join("store"),
                ..cli.nix_store_config().expect("nix-store kind")
            }
        }

        #[tokio::test]
        async fn nix_store_kind_refuses_hash_rewriting_mapping() {
            let tmp = tempfile::tempdir().expect("tempdir");
            let result = open_nix_store(
                &nix_store_config_for_test(&tmp),
                tmp.path(),
                &gradient_entity::RotatedHashMapping,
            )
            .await;
            assert!(
                matches!(result, Err(InitError::NixStoreStorage(_))),
                "{result:?}"
            );
            assert!(!tmp.path().join("gcroots").exists());
        }

        #[tokio::test]
        async fn nix_store_kind_refuses_unreachable_daemon() {
            let tmp = tempfile::tempdir().expect("tempdir");
            let result = open_nix_store(
                &nix_store_config_for_test(&tmp),
                tmp.path(),
                &gradient_entity::IdentityMapping,
            )
            .await;
            let Err(InitError::NixStoreStorage(message)) = result else {
                panic!("{result:?}");
            };
            assert!(message.contains("daemon.sock"), "{message}");
        }

        #[tokio::test]
        async fn init_refuses_invalid_storage_settings_before_database_connection() {
            let mut cli = gradient_test_support::cli::test_cli();
            cli.storage.backend = NarStoreKind::S3;
            cli.database.url = Some("postgres://127.0.0.1:1/unreachable".into());
            let Err(error) = init_state(cli, Vec::new(), ServerExtensions::default()).await else {
                panic!("bootstrap fails");
            };
            assert!(
                matches!(
                    error,
                    InitError::StorageSettings(StorageSettingsError::S3KindWithoutBucket)
                ),
                "{error}"
            );
        }
    }
}
