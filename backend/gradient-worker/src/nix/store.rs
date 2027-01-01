/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Every daemon op is executing inside [`PooledConnectionGuard::execute`].
//! The guard is discarding the connection unless the op returned cleanly.
//! A recycled mid-protocol socket would surface as `serialised integer N is too large`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::pin::{Pin, pin};
use std::sync::{Arc, LazyLock};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::stream::{self, StreamExt as _};
use gradient_derivation::{Derivation, parse_drv};
use gradient_sources::StoreDaemonError;
use gradient_util::nar::single_file_nar;
use gradient_util::store_path::{nix_store_path, strip_store_prefix};
use gradient_util::sync::Mutex;
use gradient_wire::content_addressed_store_path_from_name_address_references::path_for;
use harmonia_protocol::FEATURE_PREPARE_SANDBOX;
use harmonia_protocol::daemon::{DaemonError, DaemonResult};
use harmonia_protocol::daemon_wire::types2::GCAction;
use harmonia_protocol::types::ClientOptions;
use harmonia_protocol::valid_path_info::{UnkeyedValidPathInfo, ValidPathInfo};
use harmonia_store_content_address::{ContentAddress, ContentAddressMethodAlgorithm};
use harmonia_store_derivation::realisation::{DrvOutput, Realisation, UnkeyedRealisation};
use harmonia_store_path::{StoreDir, StorePath, StorePathSet};
use harmonia_store_remote::pool::{ConnectionPool, PoolConfig, PooledConnectionGuard};
use harmonia_store_remote::{DaemonClient, DaemonStore as _};
use harmonia_utils_hash::{Algorithm, Hash, HashFormat as _};
use harmonia_utils_signature::SecretKey;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufRead, AsyncRead, ReadBuf};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, warn};

use gradient_wire::traits::{NarStream, WorkerStore};
use gradient_wire::types::Realisation as WireRealisation;
use gradient_worker_client::compression::parse_nar_hash_to_bytes;
use gradient_worker_client::nar::{PathMeta, PathMetaSource};

use super::untrusted_outputs::UntrustedOutputs;
use crate::executor::failure::ReturnJobError;

/// Nix daemons reject unsigned realisations, even from trusted users. Daemons read the trusted keys once per connection, so the worker must declare this key on a new connection before the first registration.
static SIGNING_KEY: LazyLock<SecretKey> = LazyLock::new(|| {
    SecretKey::generate(format!("gradient-worker-{}", uuid::Uuid::now_v7()))
        .expect("generate the worker's signing key: the system random number generator failed")
});

const POOL_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(600);

const POOL_CONNECT_TIMEOUT: Duration = Duration::from_secs(600);

const DAEMON_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(600);

const ORDINARY_CALL_CONNECTION_WAIT: Duration = Duration::from_millis(100);

const MAX_PREPARED_SANDBOXES: usize = 16;

const SANDBOX_REMOVAL_WAIT: Duration = Duration::from_millis(200);

const DELETE_RETRY_WAIT_MILLISECONDS: [u64; 3] = if cfg!(test) {
    [50; 3]
} else {
    [200, 5_000, 10_000]
};

/// Timer resets happen on each NAR byte read and each log line sent by the daemon. Calls only fail after the DAEMON_INACTIVITY_TIMEOUT interval with no activity. Daemons that are blocked on a lock for a store path can fail. Slow calls with progress never fail.
#[derive(Clone)]
struct DaemonStallClock(Arc<Mutex<Instant>>);

impl DaemonStallClock {
    fn start() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    fn record_move(&self) {
        *self.0.lock() = Instant::now();
    }

    async fn run_with_stall_timeout<F: Future>(&self, call: F) -> Result<F::Output> {
        let mut call = pin!(call);
        loop {
            let deadline = *self.0.lock() + DAEMON_INACTIVITY_TIMEOUT;
            tokio::select! {
                biased;
                output = &mut call => return Ok(output),
                () = tokio::time::sleep_until(deadline) => {
                    if self.0.lock().elapsed() >= DAEMON_INACTIVITY_TIMEOUT {
                        anyhow::bail!(
                            "nix-daemon moved no data for {DAEMON_INACTIVITY_TIMEOUT:?}. Another daemon may have the lock on this store path"
                        );
                    }
                }
            }
        }
    }
}

struct NarImportReader<R> {
    nar: R,
    clock: DaemonStallClock,
}

impl<R: AsyncRead + Unpin> AsyncRead for NarImportReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.nar).poll_read(cx, buf);
        if buf.filled().len() > before {
            self.clock.record_move();
        }
        polled
    }
}

impl<R: AsyncBufRead + Unpin> AsyncBufRead for NarImportReader<R> {
    fn poll_fill_buf(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<&[u8]>> {
        Pin::new(&mut self.get_mut().nar).poll_fill_buf(cx)
    }

    fn consume(mut self: Pin<&mut Self>, amt: usize) {
        if amt > 0 {
            self.clock.record_move();
        }
        Pin::new(&mut self.nar).consume(amt);
    }
}

pub(crate) fn build_pool_config(pool_size: usize) -> PoolConfig {
    PoolConfig {
        max_size: pool_size,
        connection_timeout: POOL_CONNECT_TIMEOUT,
        ..Default::default()
    }
}

pub(crate) const DEFAULT_DAEMON_SOCKET: &str = "/nix/var/nix/daemon-socket/socket";

pub struct PooledDaemonConnection {
    guard: Option<PooledConnectionGuard>,
    pool: Arc<ConnectionPool>,
    current_pool: Arc<Mutex<Arc<ConnectionPool>>>,
}

impl PooledDaemonConnection {
    pub fn mark_broken(mut self) {
        if let Some(guard) = self.guard.take() {
            guard.mark_broken();
        }
    }
}

impl Deref for PooledDaemonConnection {
    type Target = PooledConnectionGuard;

    fn deref(&self) -> &Self::Target {
        self.guard.as_ref().expect("only drop takes the guard")
    }
}

impl DerefMut for PooledDaemonConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard.as_mut().expect("only drop takes the guard")
    }
}

impl Drop for PooledDaemonConnection {
    fn drop(&mut self) {
        let current_pool = self.current_pool.lock();
        if let Some(guard) = self.guard.take()
            && !Arc::ptr_eq(&self.pool, &current_pool)
        {
            guard.mark_broken();
        }
    }
}

pub(crate) struct PreparedSandboxConnection {
    connection: Option<PooledDaemonConnection>,
    drv_path: StorePath,
    _permit: OwnedSemaphorePermit,
}

impl PreparedSandboxConnection {
    pub(crate) async fn take_daemon_connection(mut self) -> Option<PooledDaemonConnection> {
        let connection = self.connection.as_mut()?;
        let drv_path = &self.drv_path;
        let is_open = connection
            .execute(|client| async move { client.is_valid_path(drv_path).await })
            .await
            .is_ok();
        is_open.then(|| self.connection.take()).flatten()
    }
}

impl Drop for PreparedSandboxConnection {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take() {
            connection.mark_broken();
        }
    }
}

pub(crate) struct SandboxPreparation {
    build_start_signal: oneshot::Sender<()>,
    connection: AbortOnDropHandle<Option<PreparedSandboxConnection>>,
}

impl SandboxPreparation {
    pub(crate) async fn start_build_and_take_connection(
        self,
        max_wait: Duration,
    ) -> Option<PreparedSandboxConnection> {
        self.build_start_signal.send(()).ok()?;
        let prepared = tokio::time::timeout(max_wait, self.connection).await;
        prepared.ok()?.ok().flatten()
    }
}

fn prepared_sandbox_limit(pool_size: usize) -> usize {
    (pool_size / 4).min(MAX_PREPARED_SANDBOXES)
}

async fn close_idle_connections(pool: &ConnectionPool) {
    while pool.stats().await.0 > 0
        && let Ok(connection) = pool.acquire().await
    {
        connection.mark_broken();
    }
}

#[derive(Clone)]
pub struct LocalNixStore {
    socket_path: PathBuf,
    pool_size: usize,
    pool: Arc<Mutex<Arc<ConnectionPool>>>,
    metadata_lookup_daemon_connection_semaphore: Arc<Semaphore>,
    prepared_sandbox_connection_semaphore: Arc<Semaphore>,
    sandbox_preparation_cancel_token: Arc<Mutex<CancellationToken>>,
    pub(crate) untrusted_outputs: UntrustedOutputs,
}

impl std::fmt::Debug for LocalNixStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalNixStore")
            .field("socket_path", &self.socket_path)
            .finish_non_exhaustive()
    }
}

impl LocalNixStore {
    pub fn connect(pool_size: usize) -> Result<Self> {
        Self::connect_at(DEFAULT_DAEMON_SOCKET, pool_size)
    }

    pub fn connect_at(socket_path: &str, pool_size: usize) -> Result<Self> {
        Ok(Self {
            socket_path: PathBuf::from(socket_path),
            pool_size,
            pool: Arc::new(Mutex::new(Arc::new(ConnectionPool::new(
                socket_path,
                build_pool_config(pool_size),
            )))),
            metadata_lookup_daemon_connection_semaphore: Arc::new(Semaphore::new(DAEMON_LOOKUPS)),
            prepared_sandbox_connection_semaphore: Arc::new(Semaphore::new(
                prepared_sandbox_limit(pool_size),
            )),
            sandbox_preparation_cancel_token: Arc::default(),
            untrusted_outputs: UntrustedOutputs::default(),
        })
    }

    pub(crate) fn with_early_build_outputs(self, dir: PathBuf) -> Result<Self> {
        let untrusted_outputs = UntrustedOutputs::open(dir.clone()).with_context(|| {
            format!(
                "Cannot open the directory for the outputs of early builds {}.",
                dir.display()
            )
        })?;
        Ok(Self {
            untrusted_outputs,
            ..self
        })
    }

    pub(crate) async fn delete_early_build_outputs(
        &self,
        store_paths: &[String],
    ) -> Result<(), ReturnJobError> {
        for (failed_tries, wait) in DELETE_RETRY_WAIT_MILLISECONDS.into_iter().enumerate() {
            let Err(error) = self
                .try_delete_early_build_outputs_and_referrers(store_paths)
                .await
            else {
                return Ok(());
            };
            let error = match error.downcast::<ReturnJobError>() {
                Ok(still_held) => return Err(still_held),
                Err(error) => error,
            };
            debug!(
                error = format!("{error:#}"),
                "The worker failed to delete the outputs of a build that ran before the inputs were saved. The worker retries."
            );
            if failed_tries == 0 {
                self.reset_connection_pool().await;
            }
            tokio::time::sleep(Duration::from_millis(wait)).await;
        }
        self.try_delete_early_build_outputs_and_referrers(store_paths)
            .await
            .map_err(|error| {
                error
                    .downcast()
                    .unwrap_or_else(ReturnJobError::EarlyOutputDeleteFailed)
            })
    }

    async fn try_delete_early_build_outputs_and_referrers(
        &self,
        store_paths: &[String],
    ) -> Result<()> {
        let untrusted = self
            .untrusted_outputs
            .wait_for_unused_early_build_store_paths(store_paths)
            .await?;
        let valid = self.query_valid_paths_with_early_builds(&untrusted).await?;
        if valid.is_empty() {
            return Ok(());
        }
        let paths_to_delete = self.with_referrers(valid).await?;
        let claim = self
            .untrusted_outputs
            .claim_for_deletion(&paths_to_delete)?;
        let _no_new_preparations = self.stop_sandbox_preparations().await?;
        self.delete_store_paths(&paths_to_delete).await?;
        claim.commit_inputs();
        Ok(())
    }

    async fn with_referrers(&self, store_paths: HashSet<String>) -> Result<HashSet<String>> {
        let mut unchecked: Vec<String> = store_paths.iter().cloned().collect();
        let mut found = store_paths;
        while let Some(path) = unchecked.pop() {
            for referrer in self.query_referrers(&path).await? {
                let unused = self
                    .untrusted_outputs
                    .wait_for_unused_early_build_store_paths(std::slice::from_ref(&referrer))
                    .await?;
                anyhow::ensure!(
                    !unused.is_empty(),
                    "Note the reference from {referrer} to {path}. Another build can still use {path}."
                );
                if found.insert(referrer.clone()) {
                    unchecked.push(referrer);
                }
            }
        }
        Ok(found)
    }

    async fn query_referrers(&self, store_path: &str) -> Result<Vec<String>> {
        let asked = parse_store_path(store_path)?;
        let (_permit, mut guard) = self.acquire_lookup_permit_and_connection().await?;
        let referrers = DaemonStallClock::start()
            .run_with_stall_timeout(
                guard.execute(|client| async move { client.query_referrers(&asked).await }),
            )
            .await
            .context("query_referrers")?
            .map_err(|e| anyhow::anyhow!("query_referrers failed for {store_path}: {e}"))?;
        Ok(referrers
            .iter()
            .map(|path| nix_store_path(&path.to_string()))
            .filter(|path| path != store_path)
            .collect())
    }

    pub(crate) async fn delete_unbuilt_early_build_records(&self) -> Result<()> {
        let mut unbuilt = self.untrusted_outputs.unused_store_paths();
        let built = self.query_valid_paths_with_early_builds(&unbuilt).await?;
        unbuilt.retain(|path| !built.contains(path));
        self.untrusted_outputs.remove_store_paths(&unbuilt);
        Ok(())
    }

    async fn delete_store_paths(&self, store_paths: &HashSet<String>) -> Result<()> {
        let paths_to_delete: StorePathSet = store_paths
            .iter()
            .map(|path| parse_store_path(path))
            .collect::<Result<_>>()?;
        let mut guard = self.acquire().await?;
        DaemonStallClock::start()
            .run_with_stall_timeout(guard.execute(|client| async move {
                client
                    .collect_garbage(GCAction::DeleteSpecific, &paths_to_delete, false, u64::MAX)
                    .await
            }))
            .await
            .context("collect_garbage")?
            .map_err(|e| anyhow::anyhow!("collect_garbage failed: {e}"))?;
        Ok(())
    }

    /// The Nix daemon keeps a garbage collection root for each path a connection used until that connection closes.
    pub async fn reset_connection_pool(&self) {
        let pool = ConnectionPool::new(&self.socket_path, build_pool_config(self.pool_size));
        let replaced = std::mem::replace(&mut *self.pool.lock(), Arc::new(pool));
        self.cancel_waiting_preparations();
        close_idle_connections(&replaced).await;
    }

    async fn acquire_lookup_permit_and_connection(
        &self,
    ) -> Result<(SemaphorePermit<'_>, PooledDaemonConnection)> {
        let permit = self
            .metadata_lookup_daemon_connection_semaphore
            .acquire()
            .await
            .map_err(|e| anyhow::anyhow!("acquire permit for metadata lookup on daemon: {e}"))?;
        Ok((permit, self.acquire().await?))
    }

    pub async fn open_unshared_connection(
        &self,
    ) -> DaemonResult<DaemonClient<OwnedReadHalf, OwnedWriteHalf>> {
        DaemonClient::builder()
            .connect_unix(&self.socket_path)
            .await
    }

    pub async fn acquire(&self) -> Result<PooledDaemonConnection> {
        let pool = self.pool.lock().clone();
        let acquired = async {
            let mut guard = pin!(pool.acquire());
            match tokio::time::timeout(ORDINARY_CALL_CONNECTION_WAIT, guard.as_mut()).await {
                Ok(guard) => guard,
                Err(_) => {
                    let (_, active, capacity) = pool.stats().await;
                    if active == capacity {
                        self.cancel_waiting_preparations();
                    }
                    guard.await
                }
            }
        };
        let guard = tokio::time::timeout(POOL_ACQUIRE_TIMEOUT, acquired)
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "acquire daemon connection: timed out after {POOL_ACQUIRE_TIMEOUT:?}"
                )
            })?
            .map_err(|e| anyhow::anyhow!("acquire daemon connection: {e}"))?;
        Ok(self.connection_with_pool(Arc::clone(&pool), guard))
    }

    fn connection_with_pool(
        &self,
        pool: Arc<ConnectionPool>,
        guard: PooledConnectionGuard,
    ) -> PooledDaemonConnection {
        PooledDaemonConnection {
            guard: Some(guard),
            pool,
            current_pool: Arc::clone(&self.pool),
        }
    }

    fn cancel_waiting_preparations(&self) {
        std::mem::take(&mut *self.sandbox_preparation_cancel_token.lock()).cancel();
    }

    async fn stop_sandbox_preparations(&self) -> Result<SemaphorePermit<'_>> {
        let limit = prepared_sandbox_limit(self.pool_size);
        let semaphore = &self.prepared_sandbox_connection_semaphore;
        let had_sandbox_preparations = semaphore.available_permits() < limit;
        let (permits, ()) = tokio::join!(
            biased;
            semaphore.acquire_many(u32::try_from(limit)?),
            async { self.cancel_waiting_preparations() },
        );
        if had_sandbox_preparations {
            tokio::time::sleep(SANDBOX_REMOVAL_WAIT).await;
        }
        Ok(permits?)
    }

    pub(crate) fn prepare_sandbox_and_hold(
        &self,
        drv_path: String,
        options: ClientOptions,
    ) -> SandboxPreparation {
        let store = self.clone();
        let cancelled = self.sandbox_preparation_cancel_token.lock().clone();
        let (build_start_signal, build_started) = oneshot::channel();
        #[expect(
            clippy::disallowed_methods,
            reason = "aborted together with its handle"
        )]
        let connection = tokio::spawn(async move {
            let prepared = async {
                let prepared = store.try_prepare_build_sandbox(&drv_path, options).await?;
                build_started.await.ok()?;
                Some(prepared)
            };
            cancelled.run_until_cancelled(prepared).await.flatten()
        });
        SandboxPreparation {
            build_start_signal,
            connection: AbortOnDropHandle::new(connection),
        }
    }

    async fn try_prepare_build_sandbox(
        &self,
        drv_path: &str,
        options: ClientOptions,
    ) -> Option<PreparedSandboxConnection> {
        let permits = Arc::clone(&self.prepared_sandbox_connection_semaphore);
        let permit = permits.try_acquire_owned().ok()?;
        let preparation = async {
            let path = parse_store_path(drv_path)?;
            let pool = self.pool.lock().clone();
            let guard = pool.acquire().await?;
            let mut connection = self.connection_with_pool(pool, guard);
            let requested = &path;
            let prepared = connection
                .execute(|client| async move {
                    if !client.has_feature(FEATURE_PREPARE_SANDBOX) {
                        return Ok(false);
                    }
                    client.set_options(&options).await?;
                    client.prepare_sandbox(Some(requested)).await
                })
                .await?;
            anyhow::Ok(prepared.then_some((path, connection)))
        };
        let prepared = preparation.await.unwrap_or_else(|e| {
            debug!(drv = %drv_path, error = format!("{e:#}"), "no sandbox prepared; the build starts without one");
            None
        });
        let (drv_path, connection) = prepared?;
        Some(PreparedSandboxConnection {
            connection: Some(connection),
            drv_path,
            _permit: permit,
        })
    }

    /// `is_valid_path` is the authoritative check for a parent the daemon will accept.
    /// `query_path_info` can still report metadata after a GC race or an interrupted import.
    /// That false positive would make the prefetch walk skip a path the daemon then rejects.
    pub async fn has_path(&self, store_path: &str) -> Result<bool> {
        if self.untrusted_outputs.contains(store_path) {
            return Ok(false);
        }
        let hash_name = strip_store_prefix(store_path);
        let sp = StorePath::from_base_path(hash_name).map_err(|cause| {
            StoreDaemonError::InvalidStorePath {
                path: store_path.to_owned(),
                cause,
            }
        })?;

        let (_permit, mut guard) = self.acquire_lookup_permit_and_connection().await?;
        DaemonStallClock::start()
            .run_with_stall_timeout(
                guard.execute(|client| async move { client.is_valid_path(&sp).await }),
            )
            .await
            .with_context(|| format!("is_valid_path for {store_path}"))?
            .map_err(|e| anyhow::anyhow!("is_valid_path failed for {store_path}: {e}"))
    }

    pub async fn query_valid_paths(&self, store_paths: &[String]) -> Result<HashSet<String>> {
        let mut valid = self
            .query_valid_paths_with_early_builds(store_paths)
            .await?;
        valid.retain(|path| !self.untrusted_outputs.contains(path));
        Ok(valid)
    }

    pub(crate) async fn query_valid_early_build_inputs(
        &self,
        store_paths: &[String],
    ) -> Result<HashSet<String>> {
        let mut valid = self
            .query_valid_paths_with_early_builds(store_paths)
            .await?;
        valid.retain(|path| !self.untrusted_outputs.is_from_stopped_build(path));
        Ok(valid)
    }

    pub(crate) async fn query_valid_paths_with_early_builds(
        &self,
        store_paths: &[String],
    ) -> Result<HashSet<String>> {
        if store_paths.is_empty() {
            return Ok(HashSet::new());
        }
        let caller_path_by_store_path: BTreeMap<StorePath, &String> = store_paths
            .iter()
            .map(|path| Ok((parse_store_path(path)?, path)))
            .collect::<Result<_>>()?;
        let asked: StorePathSet = caller_path_by_store_path.keys().cloned().collect();

        let (_permit, mut guard) = self.acquire_lookup_permit_and_connection().await?;
        let valid = DaemonStallClock::start()
            .run_with_stall_timeout(
                guard
                    .execute(|client| async move { client.query_valid_paths(&asked, false).await }),
            )
            .await
            .context("query_valid_paths")?
            .map_err(|e| anyhow::anyhow!("query_valid_paths failed: {e}"))?;
        Ok(valid
            .iter()
            .filter_map(|path| caller_path_by_store_path.get(path))
            .map(|path| (*path).clone())
            .collect())
    }

    pub async fn write_derivation(&self, drv_path: &str, drv_bytes: &[u8]) -> Result<()> {
        let nar = single_file_nar(drv_bytes, false);
        let info = build_text_drv_valid_path_info(drv_path, drv_bytes, &nar)?;
        self.import_nar(&info, nar.as_slice()).await
    }

    pub async fn local_store_valid_path_hashes(&self) -> Result<Vec<String>> {
        let mut guard = self.acquire().await?;
        let paths = DaemonStallClock::start()
            .run_with_stall_timeout(
                guard.execute(|client| async move { client.query_all_valid_paths().await }),
            )
            .await
            .context("query_all_valid_paths")?
            .map_err(|e| anyhow::anyhow!("query_all_valid_paths failed: {e}"))?;
        Ok(paths
            .iter()
            .filter(|path| !self.untrusted_outputs.contains(&path.to_string()))
            .map(|path| path.hash().to_string())
            .collect())
    }

    pub async fn nar_sizes(&self, store_paths: &[String]) -> Vec<Option<u64>> {
        stream::iter(store_paths.iter().cloned())
            .map(|path| async move {
                self.query_path_record(&path)
                    .await
                    .map(|info| info.nar_size)
                    .inspect_err(|e| debug!(path = %path, error = %e, "nar size unknown"))
                    .ok()
            })
            .buffered(DAEMON_LOOKUPS)
            .collect()
            .await
    }

    pub async fn has_nar_hash(&self, store_path: &str, nar_hash: &str) -> Result<bool> {
        let record = self.query_path_record(store_path).await?;
        Ok(record.nar_hash.digest_bytes() == parse_nar_hash_to_bytes(nar_hash)?)
    }

    pub(crate) async fn nar_hash(&self, store_path: &str) -> Result<String> {
        let record = self.query_path_record(store_path).await?;
        Ok(record.nar_hash.as_base32().to_string())
    }

    async fn query_path_record(&self, store_path: &str) -> Result<UnkeyedValidPathInfo> {
        let base = strip_store_prefix(store_path);
        let sp = StorePath::from_base_path(base).map_err(|cause| {
            StoreDaemonError::InvalidStorePath {
                path: store_path.to_owned(),
                cause,
            }
        })?;

        let (_permit, mut guard) = self.acquire_lookup_permit_and_connection().await?;
        DaemonStallClock::start()
            .run_with_stall_timeout(
                guard.execute(|client| async move { client.query_path_info(&sp).await }),
            )
            .await
            .with_context(|| format!("query_path_info for {store_path}"))?
            .map_err(|e| anyhow::anyhow!("query_path_info failed for {store_path}: {e}"))?
            .ok_or_else(|| {
                anyhow::anyhow!("query_path_info: path not in local store: {store_path}")
            })
    }

    pub async fn import_nar(
        &self,
        info: &ValidPathInfo,
        mut nar: impl tokio::io::AsyncBufRead + Send + Unpin,
    ) -> Result<()> {
        let path = nix_store_path(&info.path.to_string());
        let imported = std::slice::from_ref(&path);
        let untrusted = self
            .untrusted_outputs
            .wait_for_unused_early_build_store_paths(imported)
            .await?;
        if self
            .query_valid_paths_with_early_builds(&untrusted)
            .await?
            .contains(&path)
            && self.query_path_record(&path).await?.nar_hash == info.info.nar_hash
        {
            tokio::io::copy_buf(&mut nar, &mut tokio::io::sink()).await?;
        } else {
            self.delete_early_build_outputs(imported).await?;
            self.send_nar_to_daemon(info, nar).await?;
        }
        let untrusted = self
            .untrusted_outputs
            .wait_for_unused_early_build_store_paths(imported)
            .await?;
        if !untrusted.is_empty() {
            let registered = self.query_path_record(&path).await?;
            if registered.nar_hash != info.info.nar_hash {
                return Err(ReturnJobError::EarlyOutputDeleteFailed(anyhow::anyhow!("An early build whose inputs were never committed already registered different content at store path {path}. The worker can retry the download.")).into());
            }
            self.untrusted_outputs.remove_store_paths(imported);
            self.untrusted_outputs
                .filter_store_paths_used_by_early_build(imported)?;
        }
        Ok(())
    }

    async fn send_nar_to_daemon(
        &self,
        info: &ValidPathInfo,
        nar: impl tokio::io::AsyncBufRead + Send + Unpin,
    ) -> Result<()> {
        let mut guard = self.acquire().await?;
        let clock = DaemonStallClock::start();
        let nar = NarImportReader {
            nar,
            clock: clock.clone(),
        };
        let logs_clock = clock.clone();
        clock
            .run_with_stall_timeout(guard.execute(|client| async move {
                let logs = client.add_to_store_nar(info, nar, false, true);
                let mut logs = pin!(logs);
                while let Some(_msg) = logs.next().await {
                    logs_clock.record_move();
                }
                logs.await
            }))
            .await
            .with_context(|| format!("daemon add_to_store_nar({})", info.path))?
            .map_err(|e| anyhow::anyhow!("daemon add_to_store_nar({}) failed: {e}", info.path))
    }

    pub async fn register_realisations(&self, realisations: &[WireRealisation]) -> Result<()> {
        if realisations.is_empty() {
            return Ok(());
        }
        let realisations = realisations
            .iter()
            .map(signed_daemon_realisation)
            .collect::<Result<Vec<_>>>()?;
        let options = build_worker_trusting_client_options();

        let clock = DaemonStallClock::start();
        clock
            .run_with_stall_timeout(async {
                let mut client = self.open_unshared_connection().await?;
                client.set_options(&options).await?;
                for realisation in &realisations {
                    clock.record_move();
                    client.register_drv_output(realisation).await?;
                }
                Ok::<_, DaemonError>(())
            })
            .await
            .context("register_drv_output")?
            .map_err(|e| anyhow::anyhow!("register_drv_output failed: {e}"))
    }

    pub async fn add_indirect_root(&self, gcroot_symlink: &std::path::Path) -> Result<()> {
        let bytes = bytes::Bytes::copy_from_slice(gcroot_symlink.as_os_str().as_encoded_bytes());

        let mut guard = self.acquire().await?;
        DaemonStallClock::start()
            .run_with_stall_timeout(
                guard.execute(|client| async move { client.add_indirect_root(&bytes).await }),
            )
            .await
            .with_context(|| format!("add_indirect_root for {}", gcroot_symlink.display()))?
            .map_err(|e| {
                anyhow::anyhow!(
                    "add_indirect_root failed for {}: {e}",
                    gcroot_symlink.display()
                )
            })
    }
}

const DAEMON_LOOKUPS: usize = 32;

fn parse_store_path(path: &str) -> Result<StorePath> {
    StorePath::from_base_path(strip_store_prefix(path)).map_err(|cause| {
        StoreDaemonError::InvalidStorePath {
            path: path.to_owned(),
            cause,
        }
        .into()
    })
}

pub(crate) fn referenced_store_paths(drv: &Derivation) -> Vec<String> {
    drv.input_derivations
        .iter()
        .map(|input| input.path.clone())
        .chain(drv.input_sources.iter().cloned())
        .collect()
}

fn build_text_drv_valid_path_info(
    drv_path: &str,
    drv_bytes: &[u8],
    nar: &[u8],
) -> Result<ValidPathInfo> {
    let path = parse_store_path(drv_path)?;
    let drv =
        parse_drv(drv_bytes).with_context(|| format!("parse {drv_path} to find its references"))?;
    let references: StorePathSet = referenced_store_paths(&drv)
        .iter()
        .map(|reference| parse_store_path(reference))
        .collect::<Result<_>>()?;
    let ca = ContentAddress::Text(harmonia_utils_hash::Sha256::digest(drv_bytes));
    let computed = path_for(path.name().as_ref(), &ca, &references)?;
    anyhow::ensure!(
        computed == path,
        "The text of {drv_path} does not match its store path: its text and references hash to {computed}"
    );
    let nar_hash = Hash::new(Algorithm::SHA256, &Sha256::digest(nar))
        .try_into()
        .map_err(|e| anyhow::anyhow!("nar hash: {e}"))?;

    Ok(ValidPathInfo {
        path,
        info: UnkeyedValidPathInfo {
            deriver: None,
            nar_hash,
            references,
            registration_time: None,
            nar_size: nar.len() as u64,
            ultimate: false,
            signatures: BTreeSet::new(),
            ca: Some(ca),
            store_dir: StoreDir::default(),
        },
    })
}

fn build_worker_trusting_client_options() -> ClientOptions {
    let mut options = ClientOptions::default();
    options.other_settings.insert(
        "extra-trusted-public-keys".into(),
        SIGNING_KEY.to_public_key().to_string().into(),
    );
    options
}

fn signed_daemon_realisation(realisation: &WireRealisation) -> Result<Realisation> {
    let key = DrvOutput {
        drv_path: parse_store_path(&realisation.drv_path)?,
        output_name: realisation
            .output
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid output name {}: {e}", realisation.output))?,
    };
    let mut value = UnkeyedRealisation {
        out_path: parse_store_path(&realisation.path)?,
        signatures: BTreeSet::new(),
    };
    value.signatures.insert(value.sign(&key, &SIGNING_KEY));
    Ok(Realisation { key, value })
}

#[async_trait]
impl WorkerStore for LocalNixStore {
    async fn has_path(&self, store_path: &str) -> Result<bool> {
        self.has_path(store_path).await
    }

    async fn add_nar(&self, name: &str, nar: NarStream) -> Result<String> {
        let mut guard = self.acquire().await?;
        let clock = DaemonStallClock::start();
        let nar = NarImportReader {
            nar: tokio::io::BufReader::with_capacity(256 * 1024, nar),
            clock: clock.clone(),
        };
        let logs_clock = clock.clone();
        let method = ContentAddressMethodAlgorithm::NixArchive(Algorithm::SHA256);
        let references = BTreeSet::new();
        let added = clock
            .run_with_stall_timeout(guard.execute(|client| async move {
                let logs = client.add_ca_to_store(name, method, &references, false, nar);
                let mut logs = pin!(logs);
                while let Some(_msg) = logs.next().await {
                    logs_clock.record_move();
                }
                logs.await
            }))
            .await
            .with_context(|| format!("daemon add_ca_to_store({name})"))?
            .map_err(|e| anyhow::anyhow!("daemon add_ca_to_store({name}) failed: {e}"))?;
        let path = added.info.store_dir.display(&added.path).to_string();
        debug!(%path, bytes = added.info.nar_size, "added NAR to local store");
        Ok(path)
    }

    async fn local_store_valid_path_hashes(&self) -> Result<Vec<String>> {
        self.local_store_valid_path_hashes().await
    }
}

#[async_trait]
impl PathMetaSource for LocalNixStore {
    async fn path_meta(&self, store_path: &str) -> Option<PathMeta> {
        let base = strip_store_prefix(store_path);
        let sp = match StorePath::from_base_path(base) {
            Ok(sp) => sp,
            Err(e) => {
                warn!(store_path, error = %e, "gather_path_meta: invalid store path");
                return None;
            }
        };

        let (_permit, mut guard) = match self.acquire_lookup_permit_and_connection().await {
            Ok(acquired) => acquired,
            Err(e) => {
                warn!(store_path, error = %e, "gather_path_meta: could not acquire store connection");
                return None;
            }
        };

        let path_info = match DaemonStallClock::start()
            .run_with_stall_timeout(
                guard.execute(|client| async move { client.query_path_info(&sp).await }),
            )
            .await
            .and_then(|lookup| lookup.map_err(|e| anyhow::anyhow!("{e}")))
        {
            Ok(Some(pi)) => pi,
            Ok(None) => {
                warn!(
                    store_path,
                    "gather_path_meta: path not found in local store"
                );
                return None;
            }
            Err(e) => {
                warn!(
                    store_path,
                    error = %e,
                    "gather_path_meta: query_path_info failed; discarding daemon connection"
                );
                return None;
            }
        };

        let references: Vec<String> = path_info
            .references
            .iter()
            .map(|r: &StorePath| {
                let s = r.to_string();
                s.strip_prefix("/nix/store/").unwrap_or(&s).to_owned()
            })
            .collect();

        let deriver = path_info.deriver.as_ref().map(|d| d.to_string());
        let ca = path_info.ca.as_ref().map(|c| c.to_string());

        Some(PathMeta {
            nar_size: Some(path_info.nar_size),
            references,
            deriver,
            ca,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::executor::early_build_tests::{EarlyBuildTest, target_output};
    use gradient_daemon::mock::MockBackend;
    use gradient_daemon::mock::nar::{NarFile, encode};
    use harmonia_protocol::daemon::{
        DaemonResult, DaemonStore, FutureResultExt as _, HandshakeDaemonStore, ResultLog,
        ResultLogExt as _, TrustLevel,
    };
    use harmonia_store_content_address::make_store_path_from_ca;
    use harmonia_store_path::StorePathName;
    use harmonia_utils_signature::PublicKey;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(crate) fn content_addressed(
        name: &str,
        nar_sha256: &[u8],
        nar_size: u64,
    ) -> Result<ValidPathInfo> {
        let hash = Hash::new(Algorithm::SHA256, nar_sha256);
        let store_dir = StoreDir::default();
        let name: StorePathName = name
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid store path name {name}: {e}"))?;
        let path = make_store_path_from_ca(&store_dir, name, ContentAddress::NixArchive(hash));
        let nar_hash = hash
            .try_into()
            .map_err(|e| anyhow::anyhow!("nar hash: {e}"))?;

        Ok(ValidPathInfo {
            path,
            info: UnkeyedValidPathInfo {
                deriver: None,
                nar_hash,
                references: BTreeSet::new(),
                registration_time: None,
                nar_size,
                ultimate: false,
                signatures: BTreeSet::new(),
                ca: Some(ContentAddress::NixArchive(hash)),
                store_dir,
            },
        })
    }

    #[derive(Default)]
    struct FakeNixDaemonConnectionAndQueryCounters {
        connections: AtomicUsize,
        running: AtomicUsize,
        most_running: AtomicUsize,
    }

    struct TestNixDaemonConnectionAnsweringDelayedPathQueriesAndCountingConcurrentQueries(
        Arc<FakeNixDaemonConnectionAndQueryCounters>,
    );

    impl HandshakeDaemonStore
        for TestNixDaemonConnectionAnsweringDelayedPathQueriesAndCountingConcurrentQueries
    {
        type Store = Self;

        fn handshake(self) -> impl ResultLog<Output = DaemonResult<Self>> + Send {
            std::future::ready(Ok(self)).empty_logs()
        }
    }

    impl DaemonStore
        for TestNixDaemonConnectionAnsweringDelayedPathQueriesAndCountingConcurrentQueries
    {
        fn trust_level(&self) -> Option<TrustLevel> {
            None
        }

        fn shutdown(&mut self) -> impl Future<Output = DaemonResult<()>> + Send + '_ {
            std::future::ready(Ok(()))
        }

        fn query_path_info<'a>(
            &'a mut self,
            path: &'a StorePath,
        ) -> impl ResultLog<Output = DaemonResult<Option<UnkeyedValidPathInfo>>> + Send + 'a
        {
            let counters = self.0.clone();
            async move {
                let running = counters.running.fetch_add(1, Ordering::SeqCst) + 1;
                counters.most_running.fetch_max(running, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
                counters.running.fetch_sub(1, Ordering::SeqCst);
                let info = content_addressed(path.name().as_ref(), &Sha256::digest(b"nar"), 3)
                    .expect("content addressed path info");
                Ok(Some(info.info))
            }
            .empty_logs()
        }
    }

    async fn start_mock_daemon_with_store(
        directory: &std::path::Path,
    ) -> (
        Arc<MockBackend>,
        LocalNixStore,
        tokio::task::JoinSet<Result<()>>,
    ) {
        let config = serde_json::json!({
            "worker": "worker",
            "timing": {
                "seed": 1,
                "scale": 1.0,
                "buildMs": { "dist": "fixed", "ms": 0 },
                "chunkMs": { "dist": "fixed", "ms": 0 },
                "chunkBytes": 65536,
            },
            "derivations": {},
        });
        let config = serde_json::from_value(config).unwrap();
        let backend = MockBackend::new(config, directory.join("store"), None, None)
            .await
            .unwrap();
        let socket = directory.join("daemon.sock");
        let listener = gradient_daemon::server::bind(&socket).await.unwrap();
        let mut server = tokio::task::JoinSet::new();
        server.spawn(gradient_daemon::server::serve(backend.clone(), listener));
        let store = LocalNixStore::connect_at(socket.to_str().unwrap(), 1).unwrap();
        (backend, store, server)
    }

    fn known_tree_nar_bytes() -> Vec<u8> {
        let file = |contents: &str, executable| NarFile {
            contents: contents.into(),
            executable,
        };
        encode(&BTreeMap::from([
            ("bin/run".to_owned(), file("#!/bin/sh\n", true)),
            (
                "flake.nix".to_owned(),
                file("{ outputs = _: { }; }\n", false),
            ),
        ]))
        .to_vec()
    }

    #[tokio::test]
    async fn add_nar_matches_nix_store_path() {
        let directory = tempfile::tempdir().unwrap();
        let (backend, store, _server) = start_mock_daemon_with_store(directory.path()).await;

        let path = store
            .add_nar(
                "source",
                Box::new(std::io::Cursor::new(known_tree_nar_bytes())),
            )
            .await
            .unwrap();

        assert_eq!(path, "/nix/store/dd1j5yh4hhvmx5dvas3823w9di6x9iz9-source");
        assert!(store.has_path(&path).await.unwrap());
        assert_eq!(backend.0.store.all_valid_paths().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn add_cut_off_nar_fails_without_new_path() {
        let directory = tempfile::tempdir().unwrap();
        let (backend, store, _server) = start_mock_daemon_with_store(directory.path()).await;
        let nar = known_tree_nar_bytes();
        let half = nar[..nar.len() / 2].to_vec();
        let lost_connection = tokio_util::io::StreamReader::new(stream::iter([
            Ok(bytes::Bytes::from(half.clone())),
            Err(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
        ]));
        let readers: [NarStream; 2] = [
            Box::new(std::io::Cursor::new(half)),
            Box::new(lost_connection),
        ];

        for cut_off in readers {
            assert!(store.add_nar("source", cut_off).await.is_err());
            assert!(backend.0.store.all_valid_paths().unwrap().is_empty());
        }
    }

    async fn import_nar_written_in_chunks(
        chunks: usize,
        pause: Duration,
        keep_open: bool,
    ) -> Result<std::io::Result<u64>> {
        let (mut upload, daemon) = tokio::io::duplex(64);
        let writer = async move {
            for _ in 0..chunks {
                tokio::time::sleep(pause).await;
                tokio::io::AsyncWriteExt::write_all(&mut upload, b"nar")
                    .await
                    .unwrap();
            }
            if !keep_open {
                drop(upload);
            }
            std::future::pending::<std::convert::Infallible>().await
        };
        let clock = DaemonStallClock::start();
        let mut nar = NarImportReader {
            nar: tokio::io::BufReader::new(daemon),
            clock: clock.clone(),
        };
        let mut sink = tokio::io::sink();
        let import = clock.run_with_stall_timeout(tokio::io::copy_buf(&mut nar, &mut sink));
        tokio::select! {
            imported = import => imported,
            never = writer => match never {},
        }
    }

    #[derive(Clone)]
    struct DaemonRecordingImports(Arc<Mutex<Vec<ValidPathInfo>>>);

    impl HandshakeDaemonStore for DaemonRecordingImports {
        type Store = Self;

        fn handshake(self) -> impl ResultLog<Output = DaemonResult<Self>> + Send {
            std::future::ready(Ok(self)).empty_logs()
        }
    }

    impl DaemonStore for DaemonRecordingImports {
        fn trust_level(&self) -> Option<TrustLevel> {
            None
        }

        fn shutdown(&mut self) -> impl Future<Output = DaemonResult<()>> + Send + '_ {
            std::future::ready(Ok(()))
        }

        fn add_to_store_nar<'s, 'r, 'i, R>(
            &'s mut self,
            info: &'i ValidPathInfo,
            mut source: R,
            _repair: bool,
            _dont_check_sigs: bool,
        ) -> Pin<Box<dyn ResultLog<Output = DaemonResult<()>> + Send + 'r>>
        where
            R: tokio::io::AsyncBufRead + Send + Unpin + 'r,
            's: 'r,
            'i: 'r,
        {
            let imported = Arc::clone(&self.0);
            async move {
                let mut nar = Vec::new();
                let _ = tokio::io::AsyncReadExt::read_to_end(&mut source, &mut nar).await;
                imported.lock().push(info.clone());
                Ok(())
            }
            .empty_logs()
            .boxed_result()
        }

        fn add_indirect_root<'a>(
            &'a mut self,
            _path: &'a bytes::Bytes,
        ) -> impl ResultLog<Output = DaemonResult<()>> + Send + 'a {
            std::future::ready(Ok(())).empty_logs()
        }
    }

    #[derive(Clone, Default)]
    struct DaemonRequiringTrustedKey {
        trusted_keys: Vec<PublicKey>,
        registered: Arc<Mutex<Vec<Realisation>>>,
    }

    impl HandshakeDaemonStore for DaemonRequiringTrustedKey {
        type Store = Self;

        fn handshake(self) -> impl ResultLog<Output = DaemonResult<Self>> + Send {
            std::future::ready(Ok(self)).empty_logs()
        }
    }

    impl DaemonStore for DaemonRequiringTrustedKey {
        fn trust_level(&self) -> Option<TrustLevel> {
            Some(TrustLevel::Trusted)
        }

        fn shutdown(&mut self) -> impl Future<Output = DaemonResult<()>> + Send + '_ {
            std::future::ready(Ok(()))
        }

        fn set_options<'a>(
            &'a mut self,
            options: &'a ClientOptions,
        ) -> impl ResultLog<Output = DaemonResult<()>> + Send + 'a {
            if let Some(keys) = options.other_settings.get("extra-trusted-public-keys") {
                let keys = std::str::from_utf8(keys).unwrap();
                self.trusted_keys
                    .extend(keys.split_whitespace().map(|key| key.parse().unwrap()));
            }
            std::future::ready(Ok(())).empty_logs()
        }

        fn register_drv_output<'a>(
            &'a mut self,
            realisation: &'a Realisation,
        ) -> impl ResultLog<Output = DaemonResult<()>> + Send + 'a {
            let fingerprint = realisation.value.fingerprint(&realisation.key);
            let signed = realisation.value.signatures.iter().any(|signature| {
                self.trusted_keys
                    .iter()
                    .any(|key| key.verify(&fingerprint, signature))
            });
            let answer = if signed {
                self.registered.lock().push(realisation.clone());
                Ok(())
            } else {
                Err(DaemonError::custom("lacks a signature by a trusted key"))
            };
            std::future::ready(answer).empty_logs()
        }
    }

    #[tokio::test]
    async fn worker_store_realisations_pass_signature_check() {
        let daemon = DaemonRequiringTrustedKey::default();
        let registered = Arc::clone(&daemon.registered);
        let (_dir, store) = store_answered_by(daemon).await;
        let realisations = ["out", "dev"].map(|output| WireRealisation {
            drv_path: INPUT_DRV.to_owned(),
            output: output.to_owned(),
            path: format!("{SOURCE}-{output}"),
        });

        store.register_realisations(&realisations).await.unwrap();

        let registered: Vec<_> = registered
            .lock()
            .iter()
            .map(|realisation| {
                (
                    realisation.key.to_string(),
                    format!("/nix/store/{}", realisation.value.out_path),
                )
            })
            .collect();
        let input_drv = strip_store_prefix(INPUT_DRV);
        assert_eq!(
            registered,
            [
                (format!("{input_drv}^out"), format!("{SOURCE}-out")),
                (format!("{input_drv}^dev"), format!("{SOURCE}-dev")),
            ]
        );
    }

    pub(crate) async fn store_recording_imports() -> (
        tempfile::TempDir,
        LocalNixStore,
        Arc<Mutex<Vec<ValidPathInfo>>>,
    ) {
        let imported = Arc::new(Mutex::new(Vec::new()));
        let (dir, store) = store_answered_by(DaemonRecordingImports(Arc::clone(&imported))).await;
        (dir, store, imported)
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "tests stand in for their peers by hand"
    )]
    async fn store_answered_by<H>(daemon: H) -> (tempfile::TempDir, LocalNixStore)
    where
        H: HandshakeDaemonStore + Clone + Send + 'static,
        H::Store: 'static,
    {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let handler = daemon.clone();
                tokio::spawn(async move {
                    let (read, write) = tokio::io::split(stream);
                    let _ = harmonia_daemon::server::Builder::new()
                        .set_store_dir(StoreDir::default())
                        .serve_connection(read, write, handler)
                        .await;
                });
            }
        });
        let store = LocalNixStore::connect_at(socket.to_str().unwrap(), 2).unwrap();
        (dir, store)
    }

    const INPUT_DRV: &str = "/nix/store/dddddddddddddddddddddddddddddddd-input.drv";
    const SOURCE: &str = "/nix/store/ssssssssssssssssssssssssssssssss-source";

    fn target_drv_text() -> String {
        format!(
            r#"Derive([("out","/nix/store/99999999999999999999999999999999-target","","")],[("{INPUT_DRV}",["out"])],["{SOURCE}"],"x86_64-linux","/bin/sh",[],[("name","target")])"#
        )
    }

    #[tokio::test]
    async fn a_written_derivation_is_text_addressed_with_its_inputs_as_references() {
        let text = target_drv_text();
        let expected = gradient_test_support::content_address_and_store_path::compute_derivation_store_path_and_text_content_address(
            "target.drv",
            text.as_bytes(),
            &[INPUT_DRV.to_owned(), SOURCE.to_owned()],
        );
        let (_dir, store, imported) = store_recording_imports().await;

        store
            .write_derivation(&expected.store_path, text.as_bytes())
            .await
            .unwrap();

        let imported = imported.lock();
        let [info] = imported.as_slice() else {
            panic!("one import, got {}", imported.len());
        };
        assert_eq!(
            info.info.store_dir.display(&info.path).to_string(),
            expected.store_path
        );
        assert_eq!(
            info.info.ca.map(|ca| ca.to_string()),
            Some(expected.content_address)
        );
        let references: Vec<String> = info
            .info
            .references
            .iter()
            .map(|r| info.info.store_dir.display(r).to_string())
            .collect();
        assert_eq!(references, vec![INPUT_DRV.to_owned(), SOURCE.to_owned()]);
    }

    #[test]
    fn test_prepared_sandbox_limit_for_pool_size() {
        let limits = [1, 3, 4, 25, 1000].map(prepared_sandbox_limit);
        assert_eq!(limits, [0, 0, 1, 6, MAX_PREPARED_SANDBOXES]);
    }

    #[tokio::test]
    async fn a_replaced_connection_pool_closes_its_idle_connections() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let store = LocalNixStore::connect_at(socket.to_str().unwrap(), 2).unwrap();
        let serve_one = async || {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, write) = tokio::io::split(stream);
            let _ = harmonia_daemon::server::Builder::new()
                .set_store_dir(StoreDir::default())
                .serve_connection(read, write, DaemonRecordingImports(Arc::default()))
                .await;
        };

        let use_and_replace = async {
            drop(store.acquire().await.unwrap());
            store.clone().reset_connection_pool().await;
        };
        let ended = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(serve_one(), use_and_replace)
        })
        .await;

        assert!(ended.is_ok(), "the daemon still sees an open connection");
        let again = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                () = serve_one() => false,
                acquired = store.acquire() => acquired.is_ok(),
            }
        })
        .await;
        assert_eq!(again.ok(), Some(true));
    }

    #[tokio::test]
    async fn retries_of_one_deletion_replace_the_connection_pool_only_once() {
        let test = EarlyBuildTest::new().await;
        test.stop_after_early_build().await;
        let daemon = &test.fixture.daemon;
        daemon.refuse_delete.store(true, Ordering::Relaxed);
        let store = &test.executor.store;
        let first_pool = store.pool.lock().clone();
        let outputs = [target_output()];

        let (deleted, second_pool) =
            tokio::join!(store.delete_early_build_outputs(&outputs), async {
                test.fixture
                    .server
                    .wait_for_message_condition(|_| daemon.count("collect_garbage") == 2)
                    .await;
                store.pool.lock().clone()
            });

        assert!(deleted.is_err());
        assert_eq!(daemon.count("collect_garbage"), 4);
        assert!(!Arc::ptr_eq(&first_pool, &second_pool));
        assert!(Arc::ptr_eq(&second_pool, &store.pool.lock()));
    }

    #[tokio::test]
    async fn a_derivation_whose_text_does_not_match_its_path_is_refused() {
        let (_dir, store, imported) = store_recording_imports().await;
        let wrong_path = "/nix/store/wwwwwwwwwwwwwwwwwwwwwwwwwwwwwwww-target.drv";

        let written = store
            .write_derivation(wrong_path, target_drv_text().as_bytes())
            .await;

        assert!(written.is_err());
        assert!(imported.lock().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_daemon_call_without_any_data_fails_after_the_inactivity_timeout() {
        let started = Instant::now();

        let stalled = DaemonStallClock::start()
            .run_with_stall_timeout(std::future::pending::<()>())
            .await;

        assert!(stalled.is_err());
        assert_eq!(started.elapsed(), DAEMON_INACTIVITY_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_nar_import_that_keeps_moving_outlasts_the_inactivity_timeout() {
        let started = Instant::now();

        let imported = import_nar_written_in_chunks(6, DAEMON_INACTIVITY_TIMEOUT / 2, false).await;

        assert_eq!(imported.unwrap().unwrap(), 18);
        assert_eq!(started.elapsed(), DAEMON_INACTIVITY_TIMEOUT * 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_nar_import_fails_once_its_bytes_stop_moving() {
        let started = Instant::now();
        let pause = DAEMON_INACTIVITY_TIMEOUT / 2;

        let imported = import_nar_written_in_chunks(2, pause, true).await;

        assert!(imported.is_err());
        assert_eq!(started.elapsed(), pause * 2 + DAEMON_INACTIVITY_TIMEOUT);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_path_metadata_lookups_against_fake_nix_daemon_never_exceed_daemon_lookups_limit_for_running_lookups_or_connections()
     {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let counters = Arc::new(FakeNixDaemonConnectionAndQueryCounters::default());
        let mut connections = tokio::task::JoinSet::new();

        let store = LocalNixStore::connect_at(socket.to_str().unwrap(), 304).unwrap();
        let path = format!("/nix/store/{}-lookup", "b".repeat(32));
        let caller = || futures::future::join_all((0..150).map(|_| store.path_meta(&path)));
        let lookups = async { tokio::join!(caller(), caller()) };
        tokio::pin!(lookups);
        let (first, second) = loop {
            tokio::select! {
                done = &mut lookups => break done,
                accepted = listener.accept() => {
                    let (stream, _) = accepted.unwrap();
                    counters.connections.fetch_add(1, Ordering::SeqCst);
                    let handler =
                        TestNixDaemonConnectionAnsweringDelayedPathQueriesAndCountingConcurrentQueries(
                            counters.clone(),
                        );
                    connections.spawn(async move {
                        let (read, write) = tokio::io::split(stream);
                        let _ = harmonia_daemon::server::Builder::new()
                            .set_store_dir(StoreDir::default())
                            .serve_connection(read, write, handler)
                            .await;
                    });
                }
            }
        };

        assert!(first.iter().chain(&second).all(Option::is_some));
        assert!(counters.most_running.load(Ordering::SeqCst) <= DAEMON_LOOKUPS);
        assert!(counters.connections.load(Ordering::SeqCst) <= DAEMON_LOOKUPS);
    }
}
