/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashSet};
use std::future::ready;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use gradient_eval::pool::EvalPoolConfig;
use gradient_util::sync::Mutex;
use harmonia_protocol::daemon::{
    ClientOptions, DaemonError, DaemonPath, DaemonResult, DaemonStore, FutureResultExt as _,
    HandshakeDaemonStore, ResultLog, ResultLogExt as _, TrustLevel,
};
use harmonia_protocol::valid_path_info::{UnkeyedValidPathInfo, ValidPathInfo};
use harmonia_store_content_address::ContentAddressMethodAlgorithm;
use harmonia_store_derivation::derived_path::OutputName;
use harmonia_store_derivation::realisation::{DrvOutput, Realisation, UnkeyedRealisation};
use harmonia_store_path::{StoreDir, StorePath, StorePathSet};
use harmonia_store_remote::DaemonClient;
use tokio::io::{AsyncBufRead, Interest};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinSet;
use tracing::warn;

use crate::nix::store::{DEFAULT_DAEMON_SOCKET, LocalNixStore};

const STORE_CONNECTIONS: usize = 32;

type OwnPaths = Arc<Mutex<HashSet<StorePath>>>;

pub(crate) struct LimitedEvaluationDaemon {
    socket: PathBuf,
    cache: tempfile::TempDir,
    _socket_directory: tempfile::TempDir,
    _connections: JoinSet<()>,
}

impl LimitedEvaluationDaemon {
    pub(crate) async fn start(cache_dir: &str) -> Result<Self> {
        Self::start_in_front_of(Path::new(DEFAULT_DAEMON_SOCKET), cache_dir).await
    }

    async fn start_in_front_of(daemon: &Path, cache_dir: &str) -> Result<Self> {
        tokio::fs::create_dir_all(cache_dir)
            .await
            .with_context(|| format!("create {cache_dir}"))?;
        let cache = tempfile::Builder::new()
            .prefix("own-cache-")
            .tempdir_in(cache_dir)
            .with_context(|| format!("create a temporary cache folder in {cache_dir}"))?;
        let socket_directory = tempfile::tempdir().context("create a folder for the socket")?;
        let socket = socket_directory.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket)
            .with_context(|| format!("listen on {}", socket.display()))?;
        let mut connections = JoinSet::new();
        connections.spawn(accept_connections(
            listener,
            daemon.to_owned(),
            OwnPaths::default(),
        ));

        Ok(Self {
            socket,
            cache,
            _socket_directory: socket_directory,
            _connections: connections,
        })
    }

    fn socket_path(&self) -> String {
        self.socket.to_string_lossy().into_owned()
    }

    pub(crate) fn evaluator_pool_config(&self, shared: &EvalPoolConfig) -> EvalPoolConfig {
        EvalPoolConfig {
            cache_dir: self.cache.path().to_string_lossy().into_owned(),
            daemon_socket_path: Some(self.socket_path()),
            ..shared.clone()
        }
    }

    pub(crate) fn store(&self) -> Result<LocalNixStore> {
        LocalNixStore::connect_at(&self.socket_path(), STORE_CONNECTIONS)
    }
}

async fn accept_connections(listener: UnixListener, daemon: PathBuf, own_paths: OwnPaths) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    connections.spawn(answer_connection(
                        stream,
                        daemon.clone(),
                        Arc::clone(&own_paths),
                    ));
                }
                Err(error) => {
                    warn!(%error, "The restricted socket of the Nix daemon cannot accept a connection.");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            },
            Some(_) = connections.join_next() => {}
        }
    }
}

async fn answer_connection(stream: UnixStream, daemon: PathBuf, own_paths: OwnPaths) {
    let (daemon, peer_close_socket) = match connect_to_nix_daemon(&daemon).await {
        Ok(connected) => connected,
        Err(error) => {
            warn!(%error, "The restricted socket for the Nix daemon can't connect to the Nix daemon.");
            return;
        }
    };
    let (read, write) = tokio::io::split(stream);
    let server = harmonia_daemon::server::Builder::new().set_store_dir(StoreDir::default());
    // Temporary garbage collection roots end with the daemon connection. Close the evaluator's
    // connection then too, so Nix doesn't rely on lost roots.
    tokio::select! {
        biased;
        answered = server.serve_connection(
            read,
            write,
            RestrictedStoreConnection { daemon, own_paths },
        ) => {
            if let Err(error) = answered {
                tracing::debug!(%error, "a connection to the limited Nix daemon socket ended");
            }
        }
        closed = wait_for_peer_close(&peer_close_socket) => {
            tracing::debug!(?closed, "the connection to the Nix daemon ended");
        }
    }
}

async fn connect_to_nix_daemon(
    daemon: &Path,
) -> Result<(DaemonClient<OwnedReadHalf, OwnedWriteHalf>, UnixStream)> {
    let stream = UnixStream::connect(daemon).await?.into_std()?;
    let peer_close_socket = UnixStream::from_std(stream.try_clone()?)?;
    let (read, write) = UnixStream::from_std(stream)?.into_split();
    let client = DaemonClient::builder().connect(read, write).await?;
    Ok((client, peer_close_socket))
}

async fn wait_for_peer_close(stream: &UnixStream) -> std::io::Result<()> {
    while !stream.ready(Interest::READABLE).await?.is_read_closed() {
        let _ = stream.try_io(Interest::READABLE, || {
            Err::<(), _>(std::io::ErrorKind::WouldBlock.into())
        });
    }
    Ok(())
}

struct RestrictedStoreConnection<D> {
    daemon: D,
    own_paths: OwnPaths,
}

impl<D> RestrictedStoreConnection<D> {
    fn owns(&self, path: &StorePath) -> bool {
        self.own_paths.lock().contains(path)
    }

    fn check(&self, path: &StorePath) -> DaemonResult<()> {
        if self.owns(path) {
            return Ok(());
        }
        Err(DaemonError::custom(format!(
            "path '/nix/store/{path}' is not valid"
        )))
    }
}

impl<D: DaemonStore + 'static> HandshakeDaemonStore for RestrictedStoreConnection<D> {
    type Store = Self;

    fn handshake(self) -> impl ResultLog<Output = DaemonResult<Self::Store>> + Send {
        ready(Ok(self)).empty_logs()
    }
}

impl<D: DaemonStore + 'static> DaemonStore for RestrictedStoreConnection<D> {
    fn trust_level(&self) -> Option<TrustLevel> {
        self.daemon.trust_level()
    }

    fn set_options<'a>(
        &'a mut self,
        options: &'a ClientOptions,
    ) -> impl ResultLog<Output = DaemonResult<()>> + Send + 'a {
        self.daemon.set_options(options)
    }

    fn is_valid_path<'a>(
        &'a mut self,
        path: &'a StorePath,
    ) -> impl ResultLog<Output = DaemonResult<bool>> + Send + 'a {
        async move { Ok(self.owns(path) && self.daemon.is_valid_path(path).await?) }.empty_logs()
    }

    fn query_valid_paths<'a>(
        &'a mut self,
        paths: &'a StorePathSet,
        _substitute: bool,
    ) -> impl ResultLog<Output = DaemonResult<StorePathSet>> + Send + 'a {
        async move {
            let own: StorePathSet = paths
                .iter()
                .filter(|path| self.owns(path))
                .cloned()
                .collect();
            if own.is_empty() {
                return Ok(own);
            }
            self.daemon.query_valid_paths(&own, false).await
        }
        .empty_logs()
    }

    fn query_path_info<'a>(
        &'a mut self,
        path: &'a StorePath,
    ) -> impl ResultLog<Output = DaemonResult<Option<UnkeyedValidPathInfo>>> + Send + 'a {
        async move {
            if !self.owns(path) {
                return Ok(None);
            }
            self.daemon.query_path_info(path).await
        }
        .empty_logs()
    }

    fn add_to_store_nar<'s, 'r, 'i, R>(
        &'s mut self,
        info: &'i ValidPathInfo,
        source: R,
        repair: bool,
        dont_check_sigs: bool,
    ) -> Pin<Box<dyn ResultLog<Output = DaemonResult<()>> + Send + 'r>>
    where
        R: AsyncBufRead + Send + Unpin + 'r,
        's: 'r,
        'i: 'r,
    {
        async move {
            self.daemon
                .add_to_store_nar(info, source, repair, dont_check_sigs)
                .await?;
            self.own_paths.lock().insert(info.path.clone());
            Ok(())
        }
        .empty_logs()
        .boxed_result()
    }

    fn add_ca_to_store<'a, 'r, R>(
        &'a mut self,
        name: &'a str,
        cam: ContentAddressMethodAlgorithm,
        refs: &'a StorePathSet,
        repair: bool,
        source: R,
    ) -> Pin<Box<dyn ResultLog<Output = DaemonResult<ValidPathInfo>> + Send + 'r>>
    where
        R: AsyncBufRead + Send + Unpin + 'r,
        'a: 'r,
    {
        async move {
            for reference in refs {
                self.check(reference)?;
            }
            let info = self
                .daemon
                .add_ca_to_store(name, cam, refs, repair, source)
                .await?;
            self.own_paths.lock().insert(info.path.clone());
            Ok(info)
        }
        .empty_logs()
        .boxed_result()
    }

    fn ensure_path<'a>(
        &'a mut self,
        path: &'a StorePath,
    ) -> impl ResultLog<Output = DaemonResult<()>> + Send + 'a {
        async move {
            self.check(path)?;
            self.daemon.ensure_path(path).await
        }
        .empty_logs()
    }

    fn add_temp_root<'a>(
        &'a mut self,
        path: &'a StorePath,
    ) -> impl ResultLog<Output = DaemonResult<()>> + Send + 'a {
        self.daemon.add_temp_root(path)
    }

    fn add_indirect_root<'a>(
        &'a mut self,
        path: &'a DaemonPath,
    ) -> impl ResultLog<Output = DaemonResult<()>> + Send + 'a {
        self.daemon.add_indirect_root(path)
    }

    fn query_derivation_output_map<'a>(
        &'a mut self,
        path: &'a StorePath,
    ) -> impl ResultLog<Output = DaemonResult<BTreeMap<OutputName, Option<StorePath>>>> + Send + 'a
    {
        async move {
            self.check(path)?;
            self.daemon.query_derivation_output_map(path).await
        }
        .empty_logs()
    }

    fn register_drv_output<'a>(
        &'a mut self,
        realisation: &'a Realisation,
    ) -> impl ResultLog<Output = DaemonResult<()>> + Send + 'a {
        self.daemon.register_drv_output(realisation)
    }

    fn query_realisation<'a>(
        &'a mut self,
        output_id: &'a DrvOutput,
    ) -> impl ResultLog<Output = DaemonResult<Option<UnkeyedRealisation>>> + Send + 'a {
        async move {
            let realisation = self.daemon.query_realisation(output_id).await?;
            Ok(realisation.filter(|realisation| self.owns(&realisation.out_path)))
        }
        .empty_logs()
    }

    async fn shutdown(&mut self) -> DaemonResult<()> {
        self.daemon.shutdown().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nix::store::tests::content_addressed;
    use gradient_util::nar::single_file_nar;
    use sha2::{Digest as _, Sha256};

    const OWN: &str = "/nix/store/dddddddddddddddddddddddddddddddd-own";
    const FOREIGN: &str = "/nix/store/rrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrr-foreign";

    #[derive(Clone, Default)]
    struct DaemonOfAllEvaluations(Arc<Mutex<HashSet<StorePath>>>, Arc<Mutex<JoinSet<()>>>);

    impl HandshakeDaemonStore for DaemonOfAllEvaluations {
        type Store = Self;

        fn handshake(self) -> impl ResultLog<Output = DaemonResult<Self::Store>> + Send {
            ready(Ok(self)).empty_logs()
        }
    }

    impl DaemonStore for DaemonOfAllEvaluations {
        fn trust_level(&self) -> Option<TrustLevel> {
            Some(TrustLevel::Trusted)
        }

        fn is_valid_path<'a>(
            &'a mut self,
            path: &'a StorePath,
        ) -> impl ResultLog<Output = DaemonResult<bool>> + Send + 'a {
            ready(Ok(self.0.lock().contains(path))).empty_logs()
        }

        fn query_valid_paths<'a>(
            &'a mut self,
            paths: &'a StorePathSet,
            _substitute: bool,
        ) -> impl ResultLog<Output = DaemonResult<StorePathSet>> + Send + 'a {
            let valid = self.0.lock();
            let known = paths
                .iter()
                .filter(|path| valid.contains(path))
                .cloned()
                .collect();
            ready(Ok(known)).empty_logs()
        }

        fn add_to_store_nar<'s, 'r, 'i, R>(
            &'s mut self,
            info: &'i ValidPathInfo,
            mut source: R,
            _repair: bool,
            _dont_check_sigs: bool,
        ) -> Pin<Box<dyn ResultLog<Output = DaemonResult<()>> + Send + 'r>>
        where
            R: AsyncBufRead + Send + Unpin + 'r,
            's: 'r,
            'i: 'r,
        {
            async move {
                let mut nar = Vec::new();
                tokio::io::AsyncReadExt::read_to_end(&mut source, &mut nar)
                    .await
                    .map_err(|e| DaemonError::custom(e.to_string()))?;
                self.0.lock().insert(info.path.clone());
                Ok(())
            }
            .empty_logs()
            .boxed_result()
        }

        async fn shutdown(&mut self) -> DaemonResult<()> {
            Ok(())
        }
    }

    fn store_path(path: &str) -> StorePath {
        StorePath::from_base_path(gradient_util::store_path::strip_store_prefix(path)).unwrap()
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "tests stand in for their peers by hand"
    )]
    async fn limited_store_of_shared_daemon() -> (
        tempfile::TempDir,
        DaemonOfAllEvaluations,
        LimitedEvaluationDaemon,
        LocalNixStore,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("shared.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let shared = DaemonOfAllEvaluations::default();
        let handler = shared.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let connections = Arc::clone(&handler.1);
                let handler = handler.clone();
                connections.lock().spawn(async move {
                    let (read, write) = tokio::io::split(stream);
                    let _ = harmonia_daemon::server::Builder::new()
                        .set_store_dir(StoreDir::default())
                        .serve_connection(read, write, handler)
                        .await;
                });
            }
        });
        let limited = LimitedEvaluationDaemon::start_in_front_of(
            &socket,
            &dir.path().join("cache").to_string_lossy(),
        )
        .await
        .unwrap();
        let store = limited.store().unwrap();
        (dir, shared, limited, store)
    }

    #[tokio::test]
    async fn a_path_of_another_evaluation_is_not_valid_until_this_evaluation_adds_it() {
        let (_dir, shared, _limited, store) = limited_store_of_shared_daemon().await;
        shared
            .0
            .lock()
            .extend([store_path(OWN), store_path(FOREIGN)]);

        assert!(!store.has_path(OWN).await.unwrap());

        let nar = single_file_nar(b"own", false);
        let mut info = content_addressed("own", &Sha256::digest(&nar), nar.len() as u64).unwrap();
        info.path = store_path(OWN);
        store.import_nar(&info, nar.as_slice()).await.unwrap();

        assert!(store.has_path(OWN).await.unwrap());
        assert!(!store.has_path(FOREIGN).await.unwrap());
        assert_eq!(
            store
                .query_valid_paths(&[OWN.to_owned(), FOREIGN.to_owned()])
                .await
                .unwrap(),
            HashSet::from([OWN.to_owned()])
        );
    }

    #[tokio::test]
    async fn the_evaluator_connection_survives_a_failed_request_and_ends_with_the_daemon() {
        let (_dir, shared, limited, _store) = limited_store_of_shared_daemon().await;
        let connection = std::os::unix::net::UnixStream::connect(&limited.socket).unwrap();
        connection.set_nonblocking(true).unwrap();
        let mut observed = UnixStream::from_std(connection.try_clone().unwrap()).unwrap();
        let (read, write) = UnixStream::from_std(connection).unwrap().into_split();
        let mut evaluator = DaemonClient::builder().connect(read, write).await.unwrap();
        let foreign = store_path(FOREIGN);

        assert!(
            evaluator
                .query_derivation_output_map(&foreign)
                .await
                .is_err()
        );
        assert!(!evaluator.is_valid_path(&foreign).await.unwrap());

        shared.1.lock().abort_all();

        let ended = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::io::AsyncReadExt::read(&mut observed, &mut [0; 1]),
        )
        .await
        .expect("the connection of the evaluator is still open");
        assert_eq!(ended.unwrap(), 0);
    }

    #[tokio::test]
    #[ignore = "needs the Nix daemon and nix-instantiate of the host"]
    async fn nix_evaluates_through_the_limited_socket_and_sees_only_own_paths() {
        let dir = tempfile::tempdir().unwrap();
        let limited = LimitedEvaluationDaemon::start(&dir.path().to_string_lossy())
            .await
            .unwrap();
        let file = dir.path().join("source.txt");
        std::fs::write(&file, uuid::Uuid::now_v7().to_string()).unwrap();
        let expression = format!(
            r#"derivation {{ name = "limited"; system = "x86_64-linux"; builder = "/bin/sh"; src = {}; }}"#,
            file.display()
        );
        let instantiate = async |remote: Option<String>, expression: &str| {
            let mut command = tokio::process::Command::new("nix-instantiate");
            command.args(["--expr", expression]);
            if let Some(remote) = remote {
                command.env("NIX_REMOTE", remote);
            }
            command.output().await.unwrap()
        };
        let limited_remote = || Some(format!("unix://{}", limited.socket_path()));

        let own = instantiate(limited_remote(), &expression).await;
        assert!(own.status.success(), "{own:?}");
        let derivation = String::from_utf8(own.stdout).unwrap().trim().to_owned();
        let store = limited.store().unwrap();
        assert!(store.has_path(&derivation).await.unwrap(), "{derivation}");

        let foreign_file = dir.path().join("foreign.txt");
        std::fs::write(&foreign_file, uuid::Uuid::now_v7().to_string()).unwrap();
        let foreign = instantiate(
            None,
            &format!(
                r#"derivation {{ name = "foreign"; system = "x86_64-linux"; builder = "/bin/sh"; src = {}; }}"#,
                foreign_file.display()
            ),
        )
        .await;
        let foreign = String::from_utf8(foreign.stdout).unwrap().trim().to_owned();
        assert!(!store.has_path(&foreign).await.unwrap());
        let read = instantiate(
            limited_remote(),
            &format!("import (builtins.storePath {foreign})"),
        )
        .await;
        assert!(!read.status.success(), "{read:?}");
    }

    #[tokio::test]
    async fn two_limited_sockets_share_no_paths_and_no_cache_folder() {
        let (dir, _shared, limited, store) = limited_store_of_shared_daemon().await;
        let other = LimitedEvaluationDaemon::start_in_front_of(
            &dir.path().join("shared.sock"),
            &dir.path().join("cache").to_string_lossy(),
        )
        .await
        .unwrap();
        let nar = single_file_nar(b"own", false);
        let info = content_addressed("own", &Sha256::digest(&nar), nar.len() as u64).unwrap();
        let path = format!("/nix/store/{}", info.path);

        store.import_nar(&info, nar.as_slice()).await.unwrap();

        assert!(store.has_path(&path).await.unwrap());
        assert!(!other.store().unwrap().has_path(&path).await.unwrap());
        assert_ne!(limited.cache.path(), other.cache.path());
    }
}
