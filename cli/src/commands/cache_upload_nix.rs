/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use connector::api::NarinfoPart;
use futures::future::{FutureExt as _, join_all};
use futures::stream::{self, FuturesUnordered, StreamExt as _, TryStreamExt as _};
use harmonia_file_nar::NarByteStream;
use harmonia_store_path::StorePath;
use harmonia_store_remote::DaemonStore as _;
use harmonia_store_remote::UnkeyedValidPathInfo;
use harmonia_store_remote::pool::{ConnectionPool, PoolConfig};
use harmonia_utils_hash::fmt::HashFormat as _;
use harmonia_utils_hash::{Algorithm, Context};
use tokio::runtime::Handle;
use tokio::sync::{Semaphore, mpsc, oneshot};

use crate::commands::cache_upload::{NAR_CHUNK_SIZE, UploadArgs, UploadTarget, store_hash_of};
use crate::error::{CliError, FileAction};
use crate::input::client_from_config;
use crate::output::{ExitKind, Output};

/// The level is equal to the server's source NAR and the worker's `NarPush`. All objects under
/// `nars/` therefore unpack in the same way.
const NAR_ZSTD_LEVEL: i32 = 6;

const MAX_CONCURRENT_STORE_UPLOADS: usize = 64;

const MAX_COMPRESSION_THREADS_PER_NAR: u32 = 16;

const NIX_DAEMON_METADATA_CONNECTIONS: usize = 4;

const DEFAULT_SOCKET: &str = "/nix/var/nix/daemon-socket/socket";

const STORE_DIR: &str = "/nix/store";

fn pool_config() -> PoolConfig {
    PoolConfig {
        max_size: NIX_DAEMON_METADATA_CONNECTIONS,
        connection_timeout: Duration::from_secs(600),
        ..Default::default()
    }
}

fn strip_store_prefix(path: &str) -> &str {
    path.strip_prefix("/nix/store/").unwrap_or(path)
}

fn store_path_of_base(base: &str) -> String {
    format!("{STORE_DIR}/{}", strip_store_prefix(base))
}

fn top_level_store_path(path: &Path) -> Option<String> {
    let name = path.strip_prefix(STORE_DIR).ok()?.components().next()?;
    Some(store_path_of_base(name.as_os_str().to_str()?))
}

fn resolve_store_path(arg: &str) -> anyhow::Result<String> {
    let path = Path::new(arg);
    if !arg.contains('/') && !path.exists() {
        return Ok(store_path_of_base(arg));
    }

    let real = std::fs::canonicalize(path).map_err(|e| anyhow::anyhow!("resolve {arg}: {e}"))?;
    top_level_store_path(&real).ok_or_else(|| {
        anyhow::anyhow!(
            "{arg} resolves to {}, which is not in {STORE_DIR}",
            real.display()
        )
    })
}

async fn query_path_info(
    pool: &ConnectionPool,
    store_path: &str,
) -> anyhow::Result<UnkeyedValidPathInfo> {
    let sp = StorePath::from_base_path(strip_store_prefix(store_path))
        .map_err(|e| anyhow::anyhow!("invalid store path {store_path}: {e}"))?;

    let mut guard = pool
        .acquire()
        .await
        .map_err(|e| anyhow::anyhow!("acquire daemon connection: {e}"))?;

    guard
        .execute(|client| async move { client.query_path_info(&sp).await })
        .await
        .map_err(|e| anyhow::anyhow!("query_path_info failed for {store_path}: {e}"))?
        .ok_or_else(|| anyhow::anyhow!("path not in local store: {store_path}"))
}

struct PathMeta {
    references: Vec<String>,
    deriver: Option<String>,
    nar_hash_sri: String,
    nar_size: u64,
    ca: Option<String>,
}

async fn query_path_meta(
    pool: &ConnectionPool,
    seeds: Vec<String>,
    with_closure: bool,
) -> anyhow::Result<BTreeMap<String, PathMeta>> {
    let query = |path: String| async move {
        let info = query_path_info(pool, &path).await?;
        let meta = PathMeta {
            references: info
                .references
                .iter()
                .map(|r: &StorePath| strip_store_prefix(&r.to_string()).to_owned())
                .collect(),
            deriver: info.deriver.as_ref().map(|d| d.to_string()),
            nar_hash_sri: info.nar_hash.as_sri().to_string(),
            nar_size: info.nar_size,
            ca: info.ca.as_ref().map(ToString::to_string),
        };
        Ok::<_, anyhow::Error>((path, meta))
    };
    let mut found = BTreeMap::new();
    let mut queried: HashSet<String> = seeds.into_iter().collect();
    let mut queries: FuturesUnordered<_> = queried.iter().cloned().map(query).collect();
    while let Some((path, meta)) = queries.try_next().await? {
        if with_closure {
            let references = meta.references.iter().map(|r| store_path_of_base(r));
            queries.extend(
                references
                    .filter(|reference| queried.insert(reference.clone()))
                    .map(query),
            );
        }
        found.insert(path, meta);
    }
    Ok(found)
}

fn order_paths_by_references(closure: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    let mut ordered = Vec::with_capacity(closure.len());
    let mut entered: HashSet<&str> = HashSet::new();
    for start in closure.keys() {
        let mut pending = vec![(start.as_str(), false)];
        while let Some((path, references_done)) = pending.pop() {
            if references_done {
                ordered.push(path.to_owned());
                continue;
            }
            if !entered.insert(path) {
                continue;
            }
            pending.push((path, true));
            pending.extend(
                closure
                    .get(path)
                    .into_iter()
                    .flatten()
                    .filter(|reference| closure.contains_key(*reference))
                    .map(|reference| (reference.as_str(), false)),
            );
        }
    }
    ordered
}

struct ChunkHashingWriter {
    chunk: BytesMut,
    nar_piece_sender: mpsc::Sender<Bytes>,
    file_hash: Context,
    file_size: i64,
}

impl ChunkHashingWriter {
    fn new(nar_piece_sender: mpsc::Sender<Bytes>) -> Self {
        Self {
            chunk: BytesMut::new(),
            nar_piece_sender,
            file_hash: Context::new(Algorithm::SHA256),
            file_size: 0,
        }
    }

    fn send_chunk(&mut self, end: usize) -> io::Result<()> {
        self.nar_piece_sender
            .blocking_send(self.chunk.split_to(end).freeze())
            .map_err(|_| io::ErrorKind::BrokenPipe.into())
    }
}

impl Write for ChunkHashingWriter {
    fn write(&mut self, compressed: &[u8]) -> io::Result<usize> {
        self.file_hash.update(compressed);
        self.file_size += compressed.len() as i64;
        self.chunk.extend_from_slice(compressed);
        while self.chunk.len() > NAR_CHUNK_SIZE {
            self.send_chunk(NAR_CHUNK_SIZE)?;
        }
        Ok(compressed.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct CompressedNarHashAndSizes {
    file_hash: String,
    file_size: i64,
    nar_size: i64,
}

fn compression_threads(nar_size: u64, cpus: u32) -> u32 {
    const NAR_BYTES_PER_THREAD: u64 = 8 * 1024 * 1024;
    u32::try_from(nar_size / NAR_BYTES_PER_THREAD)
        .unwrap_or(u32::MAX)
        .clamp(1, cpus.min(MAX_COMPRESSION_THREADS_PER_NAR))
}

async fn stream_compressed_nar(
    store_path: PathBuf,
    threads: u32,
    nar_piece_sender: mpsc::Sender<Bytes>,
) -> io::Result<CompressedNarHashAndSizes> {
    let runtime = Handle::current();
    tokio::task::spawn_blocking(move || {
        let writer = ChunkHashingWriter::new(nar_piece_sender);
        let mut encoder = zstd::stream::write::Encoder::new(writer, NAR_ZSTD_LEVEL)?;
        if threads > 1 {
            encoder.multithread(threads)?;
        }
        let mut nar_size = 0;
        let mut nar = NarByteStream::new(store_path);
        while let Some(piece) = runtime.block_on(nar.next()) {
            let piece = piece.map_err(io::Error::other)?;
            nar_size += piece.len() as i64;
            encoder.write_all(&piece)?;
        }
        let mut writer = encoder.finish()?;
        writer.send_chunk(writer.chunk.len())?;
        Ok(CompressedNarHashAndSizes {
            file_hash: writer.file_hash.finish().as_sri().to_string(),
            file_size: writer.file_size,
            nar_size,
        })
    })
    .await?
}

async fn upload_store_path(
    target: &UploadTarget,
    store_path: &str,
    meta: PathMeta,
    compression: impl Future<Output = io::Result<CompressedNarHashAndSizes>> + Send + 'static,
    nar_pieces: mpsc::Receiver<Bytes>,
    referenced_uploads: impl Future<Output = ()>,
) -> Result<(), CliError> {
    let compression = tokio::spawn(compression);
    let narinfo = async {
        let compressed = compression
            .await
            .map_err(io::Error::other)
            .and_then(|compressed| compressed)
            .map_err(|e| CliError::file(FileAction::Read, store_path, e))?;
        Ok(NarinfoPart {
            store_path: store_path.to_owned(),
            file_hash: compressed.file_hash,
            file_size: compressed.file_size,
            nar_size: compressed.nar_size,
            nar_hash: meta.nar_hash_sri,
            references: meta.references,
            deriver: meta.deriver,
            ca: meta.ca,
        })
    };
    target
        .upload_compressed_nar(store_path, nar_pieces, narinfo, referenced_uploads)
        .await
}

pub async fn upload_paths(args: &UploadArgs, out: Output) {
    let pool = ConnectionPool::new(DEFAULT_SOCKET, pool_config());

    let seeds: Vec<String> = match args.paths.iter().map(|p| resolve_store_path(p)).collect() {
        Ok(seeds) => seeds,
        Err(e) => out.err(ExitKind::Usage, e.to_string()),
    };
    let found = query_path_meta(&pool, seeds, !args.no_closure)
        .await
        .unwrap_or_else(|e| out.err(ExitKind::Api, e.to_string()));

    let client = client_from_config(out);
    let hashes: Vec<String> = found
        .keys()
        .map(|path| store_hash_of(path).to_owned())
        .collect();
    let response = client
        .caches()
        .find_missing_nars(&args.cache, &hashes)
        .await
        .unwrap_or_else(|e| out.fail(e));
    let missing: HashSet<String> = response.missing.into_iter().collect();
    let count = found.len();
    let (mut missing, present): (BTreeMap<_, _>, BTreeMap<_, _>) = found
        .into_iter()
        .partition(|(path, _)| missing.contains(store_hash_of(path)));
    if missing.is_empty() {
        out.progress(format!("The cache already has all {count} store paths."));
    } else if !present.is_empty() {
        out.progress(format!(
            "{present} of {count} store paths are already in the cache.",
            present = present.len()
        ));
    }

    let total = missing.len();
    let missing_path_references: BTreeMap<String, Vec<String>> = missing
        .iter()
        .map(|(path, meta)| {
            let references = meta.references.iter().map(|r| store_path_of_base(r));
            (path.clone(), references.collect())
        })
        .collect();
    let target = Arc::new(UploadTarget::new(
        client,
        args.cache.clone(),
        response.accepts_parallel_chunks,
    ));
    let cpus = std::thread::available_parallelism()
        .ok()
        .and_then(|cpus| u32::try_from(cpus.get()).ok())
        .unwrap_or(1);
    let compression_thread_limit = Arc::new(Semaphore::new(cpus as usize));
    let mut path_upload_futures = HashMap::new();
    let ordered = order_paths_by_references(&missing_path_references);
    let mut uploads = stream::iter(ordered.into_iter().filter_map(|store_path| {
        let meta = missing.remove(&store_path)?;
        let referenced_uploads: Vec<_> = missing_path_references[&store_path]
            .iter()
            .filter_map(|reference| path_upload_futures.get(reference).cloned())
            .collect();
        let (finished, upload) = oneshot::channel::<()>();
        path_upload_futures.insert(store_path.clone(), upload.shared());
        let target = Arc::clone(&target);
        let threads = compression_threads(meta.nar_size, cpus);
        let permits = Arc::clone(&compression_thread_limit).acquire_many_owned(threads);
        let (nar_piece_sender, nar_pieces) = mpsc::channel(1);
        let compression = {
            let store_path = PathBuf::from(&store_path);
            async move {
                let _permits = permits.await;
                stream_compressed_nar(store_path, threads, nar_piece_sender).await
            }
        };
        Some(tokio::spawn(async move {
            out.step_start(format!("Uploading {store_path}"));
            upload_store_path(
                &target,
                &store_path,
                meta,
                compression,
                nar_pieces,
                join_all(referenced_uploads).map(drop),
            )
            .await?;
            let _ = finished.send(());
            Ok::<_, CliError>(store_path)
        }))
    }))
    .buffer_unordered(MAX_CONCURRENT_STORE_UPLOADS);
    let mut uploaded = Vec::with_capacity(total);
    while let Some(finished) = uploads.next().await {
        let store_path = finished
            .unwrap_or_else(|e| out.err(ExitKind::Api, e.to_string()))
            .unwrap_or_else(|e| out.fail(e));
        uploaded.push(store_path.clone());
        out.step_done(format!(
            "[{}/{total}] Uploaded {store_path}",
            uploaded.len()
        ));
    }
    let already_in_cache: Vec<String> = present.into_keys().collect();
    out.ok(&serde_json::json!({
        "uploaded": uploaded,
        "already_in_cache": already_in_cache,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_store_path_follows_a_relative_symlink_instead_of_prefixing_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target");
        std::fs::create_dir(&target).expect("target");
        std::os::unix::fs::symlink(&target, dir.path().join("result")).expect("symlink");
        let cwd = std::env::current_dir().expect("cwd");
        let up = "../".repeat(cwd.components().count());
        let arg = format!("./{up}{}/result", dir.path().display());

        let err = resolve_store_path(&arg).expect_err("a path outside the store is rejected");
        assert!(err.to_string().contains("not in /nix/store"), "{err}");
    }

    #[test]
    fn each_path_comes_after_the_paths_it_refers_to() {
        let closure = BTreeMap::from([
            ("a".to_owned(), vec!["a".to_owned(), "c".to_owned()]),
            ("b".to_owned(), vec![]),
            ("c".to_owned(), vec!["d".to_owned(), "b".to_owned()]),
            ("d".to_owned(), vec!["b".to_owned()]),
        ]);

        assert_eq!(order_paths_by_references(&closure), ["b", "d", "c", "a"]);
    }

    #[test]
    fn large_nars_get_more_threads_up_to_the_cpu_count() {
        assert_eq!(compression_threads(0, 8), 1);
        assert_eq!(compression_threads(32 * 1024 * 1024, 8), 4);
        assert_eq!(compression_threads(u64::MAX, 8), 8);
        assert_eq!(
            compression_threads(u64::MAX, 128),
            MAX_COMPRESSION_THREADS_PER_NAR
        );
    }

    #[test]
    fn resolve_store_path_prefixes_a_bare_store_name() {
        assert_eq!(
            resolve_store_path("abc123-hello").expect("bare name"),
            "/nix/store/abc123-hello"
        );
    }

    #[test]
    fn top_level_store_path_trims_a_path_inside_a_store_path() {
        assert_eq!(
            top_level_store_path(Path::new("/nix/store/abc123-hello/bin/hello")).as_deref(),
            Some("/nix/store/abc123-hello")
        );
        assert_eq!(top_level_store_path(Path::new("/home/result")), None);
    }

    #[tokio::test]
    async fn compressed_nar_round_trips_and_its_hash_covers_the_compressed_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("hello");
        let mut state = 1_u64;
        let incompressible: Vec<u8> = std::iter::repeat_with(|| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 56) as u8
        })
        .take(2 * NAR_CHUNK_SIZE + 1)
        .collect();
        std::fs::write(&file, incompressible).expect("write");
        let mut raw = Vec::new();
        let mut nar = NarByteStream::new(file.clone());
        while let Some(chunk) = nar.next().await {
            raw.extend_from_slice(&chunk.expect("chunk"));
        }

        let (nar_piece_sender, mut nar_pieces) = mpsc::channel(8);
        let hash_and_sizes = stream_compressed_nar(file, 2, nar_piece_sender)
            .await
            .expect("compress");
        let mut compressed = Vec::new();
        while let Some(piece) = nar_pieces.recv().await {
            assert!(piece.len() <= NAR_CHUNK_SIZE);
            compressed.extend_from_slice(&piece);
        }

        let round = zstd::decode_all(io::Cursor::new(&compressed)).expect("decode");
        assert!(round == raw);
        assert!(compressed.len() > NAR_CHUNK_SIZE);
        assert_eq!(hash_and_sizes.nar_size, raw.len() as i64);
        assert_eq!(hash_and_sizes.file_size, compressed.len() as i64);
        let file_hash = hash_and_sizes.file_hash;
        assert_eq!(
            file_hash,
            harmonia_utils_hash::Sha256::digest(&compressed)
                .as_sri()
                .to_string()
        );
        assert!(file_hash.starts_with("sha256-"));
    }
}
