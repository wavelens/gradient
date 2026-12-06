/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::GcRootSymlinkDirectory;
use anyhow::{Result, anyhow, bail};
use harmonia_store_content_address::ContentAddress;
use harmonia_store_path::{StoreDir, StorePath, StorePathSet};
use harmonia_store_path_info::{NarHash, UnkeyedValidPathInfo, ValidPathInfo};
use harmonia_store_remote::DaemonStore as _;
use harmonia_store_remote::pool::{ConnectionPool, PoolConfig, PooledConnectionGuard};
use harmonia_utils_hash::fmt::Any;
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncBufRead;

const MAX_CONNECTION_WAIT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NarPathMetadata {
    pub path: StorePath,
    pub nar_hash: NarHash,
    pub nar_size: u64,
    pub references: Vec<StorePath>,
    pub deriver: Option<StorePath>,
    pub ca: Option<ContentAddress>,
}

pub fn parse_nar_path_metadata<'a>(
    path: &str,
    nar_hash: &str,
    nar_size: u64,
    references: impl IntoIterator<Item = &'a str>,
    deriver: Option<&str>,
    ca: Option<&str>,
) -> Result<NarPathMetadata> {
    let store_path = |text: &str| {
        let base_name = text.rsplit('/').next().unwrap_or(text);
        StorePath::from_base_path(base_name)
            .map_err(|e| anyhow!("{text} is not a valid store path: {e}"))
    };
    Ok(NarPathMetadata {
        path: store_path(path)?,
        nar_hash: nar_hash
            .parse::<Any<NarHash>>()
            .map_err(|e| anyhow!("{nar_hash} is not a valid NAR hash: {e}"))?
            .into_hash(),
        nar_size,
        references: references
            .into_iter()
            .filter(|reference| !reference.is_empty())
            .map(store_path)
            .collect::<Result<_>>()?,
        deriver: deriver.map(store_path).transpose()?,
        ca: ca
            .map(|ca| {
                ca.parse::<ContentAddress>()
                    .map_err(|e| anyhow!("{ca} is not a valid content address: {e}"))
            })
            .transpose()?,
    })
}

impl NarPathMetadata {
    fn to_valid_path_info(&self) -> ValidPathInfo {
        ValidPathInfo {
            path: self.path.clone(),
            info: UnkeyedValidPathInfo {
                deriver: self.deriver.clone(),
                nar_hash: self.nar_hash,
                references: self.references.iter().cloned().collect(),
                registration_time: None,
                nar_size: self.nar_size,
                ultimate: false,
                signatures: Default::default(),
                ca: self.ca,
                store_dir: StoreDir::default(),
            },
        }
    }
}

#[derive(Clone)]
pub struct NixDaemonStore {
    connection_pool: ConnectionPool,
}

impl NixDaemonStore {
    pub fn connect(socket: &Path, max_connections: usize) -> Result<Self> {
        if max_connections == 0 {
            bail!("The connection pool for nix-daemon must have at least one connection.");
        }
        let config = PoolConfig {
            max_size: max_connections,
            ..Default::default()
        };
        Ok(Self {
            connection_pool: ConnectionPool::new(socket, config),
        })
    }

    pub async fn ping(&self) -> Result<()> {
        self.valid_paths(&[]).await.map(drop)
    }

    pub async fn connection(&self) -> Result<DaemonConnection> {
        let connection = tokio::time::timeout(MAX_CONNECTION_WAIT, self.connection_pool.acquire())
            .await
            .map_err(|_| {
                anyhow!(
                    "No connection to the nix daemon became free within {MAX_CONNECTION_WAIT:?}"
                )
            })?
            .map_err(|e| anyhow!("connect to the nix daemon: {e}"))?;
        Ok(DaemonConnection {
            connection: Some(connection),
            has_temp_root: false,
            is_broken: false,
        })
    }

    pub async fn valid_paths(&self, paths: &[StorePath]) -> Result<HashSet<StorePath>> {
        self.connection().await?.valid_paths(paths).await
    }
}

/// DaemonConnection can hold one connection to the nix daemon until drop.
/// Nix can keep temporary gc roots alive while that connection is open.
/// A connection that registered temporary gc roots does not return to the pool on drop.
/// Drop can close that connection instead.
pub struct DaemonConnection {
    connection: Option<PooledConnectionGuard>,
    has_temp_root: bool,
    is_broken: bool,
}

impl DaemonConnection {
    fn pooled_connection_mut(&mut self) -> &mut PooledConnectionGuard {
        self.connection
            .as_mut()
            .expect("Only Drop can remove the connection from DaemonConnection.")
    }

    pub async fn valid_paths(&mut self, paths: &[StorePath]) -> Result<HashSet<StorePath>> {
        let paths: StorePathSet = paths.iter().cloned().collect();
        let valid = self
            .pooled_connection_mut()
            .execute(|client| client.query_valid_paths(&paths, false))
            .await;
        self.is_broken |= valid.is_err();
        let valid = valid.map_err(|e| {
            anyhow!("The nix daemon failed to check which store paths are valid: {e}")
        })?;
        Ok(valid.into_iter().collect())
    }

    pub async fn path_nar_hash(&mut self, path: &StorePath) -> Result<Option<NarHash>> {
        let info = self
            .pooled_connection_mut()
            .execute(|client| client.query_path_info(path))
            .await;
        self.is_broken |= info.is_err();
        let info =
            info.map_err(|e| anyhow!("nix daemon failed to read metadata for {path}: {e}"))?;
        Ok(info.map(|info| info.nar_hash))
    }

    pub fn is_connection_error(&self) -> bool {
        self.is_broken
    }

    pub async fn add_nar_and_root(
        &mut self,
        info: &NarPathMetadata,
        nar: impl AsyncBufRead + Send + Unpin,
        roots: &GcRootSymlinkDirectory,
    ) -> Result<()> {
        self.add_nar(info, nar).await?;
        roots.add(&info.path)
    }

    pub async fn add_nar(
        &mut self,
        info: &NarPathMetadata,
        nar: impl AsyncBufRead + Send + Unpin,
    ) -> Result<()> {
        let valid_path_info = info.to_valid_path_info();
        self.has_temp_root = true;
        let added = self
            .pooled_connection_mut()
            .execute(|client| client.add_to_store_nar(&valid_path_info, nar, false, true))
            .await;
        self.is_broken |= added.is_err();
        added.map_err(|e| anyhow!("the nix daemon refused to add {}: {e}", info.path))
    }

    pub async fn add_temp_root(&mut self, path: &StorePath) -> Result<()> {
        self.has_temp_root = true;
        let rooted = self
            .pooled_connection_mut()
            .execute(|client| client.add_temp_root(path))
            .await;
        self.is_broken |= rooted.is_err();
        rooted.map_err(|e| {
            anyhow!("The nix daemon can't protect {path} from garbage collection: {e}")
        })
    }

    pub async fn root_existing(
        &mut self,
        path: &StorePath,
        roots: &GcRootSymlinkDirectory,
    ) -> Result<()> {
        self.add_temp_root(path).await?;
        if self
            .valid_paths(std::slice::from_ref(path))
            .await?
            .is_empty()
        {
            bail!("{path} is not in the nix store, so no gc root can protect it");
        }
        roots.add(path)
    }
}

impl Drop for DaemonConnection {
    fn drop(&mut self) {
        if (self.has_temp_root || self.is_broken)
            && let Some(connection) = self.connection.take()
        {
            connection.mark_broken();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nix_store::{
        make_single_file_nar_with_metadata, start_mock_daemon, store_path_from_hash_char,
    };
    use gradient_daemon::mock::MockBackend;
    use harmonia_utils_hash::fmt::HashFormat as _;

    #[test]
    fn parses_text_fields_into_metadata() {
        let (expected, _) = make_single_file_nar_with_metadata(
            store_path_from_hash_char('b', "b"),
            vec![store_path_from_hash_char('a', "a")],
        );
        let nar_hash = expected.nar_hash.as_base32().to_string();

        let parsed = parse_nar_path_metadata(
            &format!("/nix/store/{}", expected.path),
            &nar_hash,
            expected.nar_size,
            [
                format!("/nix/store/{}", expected.references[0]).as_str(),
                "",
            ],
            None,
            None,
        )
        .expect("parsed");

        assert_eq!(parsed, expected);
        assert!(parse_nar_path_metadata("b-b", &nar_hash, 1, [], None, None).is_err());
    }

    fn connection_ids_for_operation(backend: &MockBackend, op: &str) -> Vec<u64> {
        backend
            .0
            .journal
            .since(0)
            .into_iter()
            .filter(|entry| entry.op == op)
            .map(|entry| entry.conn)
            .collect()
    }

    #[tokio::test]
    async fn add_nar_and_root_registers_path() {
        let tmp = tempfile::tempdir().expect("tmp");
        let (_backend, store, _server) = start_mock_daemon(&tmp).await;
        let store_dir = tmp.path().join("nix-store");
        let roots =
            GcRootSymlinkDirectory::open(&tmp.path().join("gcroots"), &store_dir).expect("roots");
        let (dep, dep_nar) =
            make_single_file_nar_with_metadata(store_path_from_hash_char('1', "dep"), vec![]);
        let (top, top_nar) = make_single_file_nar_with_metadata(
            store_path_from_hash_char('2', "top"),
            vec![dep.path.clone()],
        );

        let mut connection = store.connection().await.expect("connection");
        connection
            .add_nar(&dep, &dep_nar[..])
            .await
            .expect("add dep");
        connection
            .add_nar_and_root(&top, &top_nar[..], &roots)
            .await
            .expect("add top");

        let valid = connection
            .valid_paths(&[dep.path.clone(), top.path.clone()])
            .await
            .expect("valid paths");
        assert!(valid.contains(&top.path) && valid.contains(&dep.path));
        assert_eq!(
            connection.path_nar_hash(&top.path).await.expect("nar hash"),
            Some(top.nar_hash)
        );
        assert!(roots.contains(&top.path));
        assert!(!roots.contains(&dep.path));
        assert_eq!(
            std::fs::read_link(tmp.path().join("gcroots/22").join(top.path.to_string()))
                .expect("symlink"),
            store_dir.join(top.path.to_string())
        );
    }

    #[tokio::test]
    async fn add_nar_and_root_refuses_missing_reference() {
        let tmp = tempfile::tempdir().expect("tmp");
        let (_backend, store, _server) = start_mock_daemon(&tmp).await;
        let roots =
            GcRootSymlinkDirectory::open(&tmp.path().join("gcroots"), tmp.path()).expect("roots");
        let (top, top_nar) = make_single_file_nar_with_metadata(
            store_path_from_hash_char('2', "top"),
            vec![store_path_from_hash_char('1', "missing")],
        );

        let mut connection = store.connection().await.expect("connection");
        let added = connection
            .add_nar_and_root(&top, &top_nar[..], &roots)
            .await;

        assert!(added.is_err());
        assert!(!roots.contains(&top.path));
        assert!(roots.list_shard("22").expect("list").is_empty());
        assert!(
            store
                .valid_paths(std::slice::from_ref(&top.path))
                .await
                .expect("valid paths")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn root_existing_symlinks_valid_path_and_refuses_missing_one() {
        let tmp = tempfile::tempdir().expect("tmp");
        let (_backend, store, _server) = start_mock_daemon(&tmp).await;
        let roots =
            GcRootSymlinkDirectory::open(&tmp.path().join("gcroots"), tmp.path()).expect("roots");
        let (present, nar) =
            make_single_file_nar_with_metadata(store_path_from_hash_char('1', "present"), vec![]);
        let missing = store_path_from_hash_char('3', "missing");

        let mut connection = store.connection().await.expect("connection");
        connection.add_nar(&present, &nar[..]).await.expect("add");
        connection
            .root_existing(&present.path, &roots)
            .await
            .expect("root present");

        assert!(roots.contains(&present.path));
        assert!(connection.root_existing(&missing, &roots).await.is_err());
        assert!(!roots.contains(&missing));
    }

    #[tokio::test]
    async fn connection_with_temp_roots_is_closed_and_read_only_one_is_reused() {
        let tmp = tempfile::tempdir().expect("tmp");
        let (backend, store, _server) = start_mock_daemon(&tmp).await;
        let (item, nar) =
            make_single_file_nar_with_metadata(store_path_from_hash_char('1', "item"), vec![]);

        store.ping().await.expect("first ping");
        store.ping().await.expect("second ping");
        let mut connection = store.connection().await.expect("connection");
        connection.add_nar(&item, &nar[..]).await.expect("add");
        drop(connection);
        store.ping().await.expect("ping after add");

        let read_only = connection_ids_for_operation(&backend, "query_valid_paths");
        let adding = connection_ids_for_operation(&backend, "add_to_store_nar");
        assert_eq!(read_only[0], read_only[1]);
        assert_eq!(adding, vec![read_only[0]]);
        assert_ne!(read_only[2], read_only[0]);
    }
}
