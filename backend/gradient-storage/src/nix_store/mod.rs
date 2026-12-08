/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod daemon;
mod decompress;
mod gc_roots;
mod serve;

pub use self::daemon::{
    DaemonConnection, NarPathMetadata, NixDaemonStore, parse_nar_path_metadata,
};
pub use self::decompress::decompress_nar;
pub use self::gc_roots::GcRootSymlinkDirectory;
pub use self::serve::{store_path_nar_reader, store_path_to_zstd_nar};

use anyhow::{Context as _, Result};
use bytes::Bytes;
use futures::StreamExt as _;
use futures::stream::BoxStream;
use harmonia_store_path::StorePath;
use std::io::ErrorKind;
use std::path::PathBuf;

const STORE_KEY_PREFIX: &str = "/nix/store/";

#[derive(Clone)]
pub struct HostNixStore {
    pub daemon: NixDaemonStore,
    pub roots: GcRootSymlinkDirectory,
    pub store_dir: PathBuf,
    pub zstd_level: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NarObjectLocation<'a> {
    ZstdFile(&'a str),
    StorePath(StorePath),
}

impl<'a> NarObjectLocation<'a> {
    pub fn parse(key: &'a str) -> Self {
        key.strip_prefix(STORE_KEY_PREFIX)
            .and_then(|base_name| StorePath::from_base_path(base_name).ok())
            .map_or(Self::ZstdFile(key), Self::StorePath)
    }
}

impl HostNixStore {
    pub async fn path_exists(&self, path: &StorePath) -> Result<bool> {
        match tokio::fs::symlink_metadata(self.store_dir.join(path.to_string())).await {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).with_context(|| format!("Check whether {path} is in the Nix store")),
        }
    }

    pub async fn store_path_has_gc_root_and_is_valid(&self, path: &StorePath) -> Result<bool> {
        if !self.roots.contains(path) {
            return Ok(false);
        }
        Ok(self
            .daemon
            .valid_paths(std::slice::from_ref(path))
            .await?
            .contains(path))
    }

    pub fn zstd_nar_stream(&self, path: &StorePath) -> BoxStream<'static, Result<Bytes>> {
        let read = format!("Read the store path {path} from the Nix store");
        store_path_to_zstd_nar(&self.store_dir, path, self.zstd_level)
            .map(move |chunk| chunk.context(read.clone()))
            .boxed()
    }

    pub async fn ensure_gc_roots(&self, paths: Vec<StorePath>) -> Result<usize> {
        let roots = self.roots.clone();
        tokio::task::spawn_blocking(move || {
            let mut recreated = 0;
            for path in paths.iter().filter(|path| !roots.contains(path)) {
                roots.add(path)?;
                recreated += 1;
            }
            Ok(recreated)
        })
        .await
        .context("Recreate the gc roots")?
    }

    pub async fn create_gc_root(&self, path: &StorePath) -> Result<()> {
        let roots = self.roots.clone();
        let path = path.clone();
        tokio::task::spawn_blocking(move || roots.add(&path))
            .await
            .context("Create the gc root")?
    }

    pub async fn cleanup_temp_gc_roots_in_prefix(&self, shard: &str, cutoff: i64) -> Result<u64> {
        let roots = self.roots.clone();
        let prefix = shard.to_owned();
        tokio::task::spawn_blocking(move || roots.delete_old_temp_links(&prefix, cutoff))
            .await
            .with_context(|| format!("Delete the leftover temporary gc roots in {shard}"))?
    }

    pub async fn list_gc_roots_in_prefix(&self, shard: &str) -> Result<Vec<(String, i64)>> {
        let roots = self.roots.clone();
        let prefix = shard.to_owned();
        let listed = tokio::task::spawn_blocking(move || roots.list_shard(&prefix))
            .await
            .with_context(|| format!("List the gc roots in the directory {shard}"))??;
        Ok(listed
            .into_iter()
            .map(|(path, modified)| (format!("{STORE_KEY_PREFIX}{path}"), modified))
            .collect())
    }
}

#[cfg(any(test, feature = "testing"))]
pub use self::nix_store_test_setup::*;

#[cfg(any(test, feature = "testing"))]
mod nix_store_test_setup {
    use super::*;
    use crate::NarStore;
    use gradient_daemon::mock::MockBackend;
    use gradient_daemon::mock::nar::{NarFile, encode};
    use gradient_daemon::mock::spec::{DaemonConfig, Dist, Timing};
    use harmonia_store_path_info::NarHash;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use tokio::task::JoinSet;

    pub async fn start_mock_daemon(
        tmp: &tempfile::TempDir,
    ) -> (
        Arc<MockBackend>,
        NixDaemonStore,
        JoinSet<anyhow::Result<()>>,
    ) {
        let config = DaemonConfig {
            worker: "worker".into(),
            timing: Timing {
                seed: 1,
                scale: 1.0,
                build_ms: Dist::Fixed { ms: 0.0 },
                chunk_ms: Dist::Fixed { ms: 0.0 },
                chunk_bytes: 65536,
            },
            derivations: BTreeMap::new(),
        };
        let backend = MockBackend::new(config, tmp.path().join("store"), None, None)
            .await
            .expect("mock backend");
        let socket = tmp.path().join("daemon.sock");
        let listener = gradient_daemon::server::bind(&socket).await.expect("bind");
        let mut server = JoinSet::new();
        server.spawn(gradient_daemon::server::serve(backend.clone(), listener));
        let store = NixDaemonStore::connect(&socket, 2).expect("connect");
        (backend, store, server)
    }

    pub async fn start_mock_nix_daemon_store(
        tmp: &tempfile::TempDir,
    ) -> (NarStore, JoinSet<anyhow::Result<()>>) {
        let (_backend, store, server) = start_mock_nix_daemon_store_with_backend(tmp).await;
        (store, server)
    }

    pub async fn start_mock_nix_daemon_store_with_backend(
        tmp: &tempfile::TempDir,
    ) -> (Arc<MockBackend>, NarStore, JoinSet<anyhow::Result<()>>) {
        let (backend, daemon, server) = start_mock_daemon(tmp).await;
        let store_dir = tmp.path().join("store/nix/store");
        std::fs::create_dir_all(&store_dir).expect("store dir");
        let roots =
            GcRootSymlinkDirectory::open(&tmp.path().join("gcroots"), &store_dir).expect("roots");
        let store = NarStore::nix_store(&tmp.path().join("base"), daemon, roots, &store_dir, 1)
            .expect("nix store");
        (backend, store, server)
    }

    pub fn store_path_from_hash_char(hash_char: char, name: &str) -> StorePath {
        StorePath::from_base_path(&format!("{}-{name}", hash_char.to_string().repeat(32)))
            .expect("store path")
    }

    pub fn make_single_file_nar_with_metadata(
        path: StorePath,
        references: Vec<StorePath>,
    ) -> (NarPathMetadata, Bytes) {
        let contents = path.to_string().into_bytes();
        make_single_file_nar_with_contents_and_metadata(path, references, contents)
    }

    pub fn make_single_file_nar_with_contents_and_metadata(
        path: StorePath,
        references: Vec<StorePath>,
        contents: Vec<u8>,
    ) -> (NarPathMetadata, Bytes) {
        let file = NarFile {
            contents,
            executable: false,
        };
        let nar = encode(&BTreeMap::from([(String::new(), file)]));
        let metadata = NarPathMetadata {
            path,
            nar_hash: NarHash::digest(&nar),
            nar_size: nar.len() as u64,
            references,
            deriver: None,
            ca: None,
        };
        (metadata, nar)
    }

    pub async fn add_single_file_nar_to_host_store_with_gc_root(
        store: &NarStore,
        hash_char: char,
    ) -> (NarPathMetadata, Bytes) {
        let host = store.host_store().expect("host store");
        let (metadata, nar) =
            make_single_file_nar_with_metadata(store_path_from_hash_char(hash_char, "a"), vec![]);
        host.daemon
            .connection()
            .await
            .expect("connection")
            .add_nar_and_root(&metadata, &nar[..], &host.roots)
            .await
            .expect("add");
        (metadata, nar)
    }
}
