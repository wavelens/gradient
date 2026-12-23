/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Write as _};
use std::path::Path;
use std::time::Duration;

use futures::StreamExt as _;
use futures::future::{FutureExt as _, join_all};
use harmonia_file_nar::NarByteStream;
use harmonia_store_path::StorePath;
use harmonia_store_remote::DaemonStore as _;
use harmonia_store_remote::UnkeyedValidPathInfo;
use harmonia_store_remote::pool::{ConnectionPool, PoolConfig};
use harmonia_utils_hash::Sha256;
use harmonia_utils_hash::fmt::HashFormat as _;
use tokio::sync::oneshot;

use crate::commands::cache_upload::{UploadArgs, store_hash_of, upload_bytes};
use crate::error::{CliError, FileAction};
use crate::input::client_from_config;
use crate::narinfo::Narinfo;
use crate::output::{ExitKind, Output};

/// The level is matching the server's source NAR and the worker's `NarPush`. Every object under
/// `nars/` then decompresses identically.
const NAR_ZSTD_LEVEL: i32 = 6;

const MAX_CONCURRENT_STORE_UPLOADS: usize = 4;

const DEFAULT_SOCKET: &str = "/nix/var/nix/daemon-socket/socket";

const STORE_DIR: &str = "/nix/store";

fn pool_config() -> PoolConfig {
    PoolConfig {
        max_size: 1,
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
}

async fn query_path_meta(
    pool: &ConnectionPool,
    seeds: Vec<String>,
    with_closure: bool,
) -> anyhow::Result<BTreeMap<String, PathMeta>> {
    let mut found = BTreeMap::new();
    let mut waiting = seeds;
    while let Some(path) = waiting.pop() {
        if found.contains_key(&path) {
            continue;
        }
        let info = query_path_info(pool, &path).await?;
        let references: Vec<String> = info
            .references
            .iter()
            .map(|r: &StorePath| strip_store_prefix(&r.to_string()).to_owned())
            .collect();
        if with_closure {
            waiting.extend(references.iter().map(|r| store_path_of_base(r)));
        }
        let meta = PathMeta {
            references,
            deriver: info.deriver.as_ref().map(|d| d.to_string()),
            nar_hash_sri: info.nar_hash.as_sri().to_string(),
        };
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

/// Uploading the raw NAR instead would make the worker's zstd import fail with "Unknown frame
/// descriptor".
async fn compress_store_path_nar(store_path: &Path) -> io::Result<(Vec<u8>, String, i64)> {
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), NAR_ZSTD_LEVEL)?;
    let mut nar_size = 0;
    let mut nar = NarByteStream::new(store_path.to_path_buf());
    while let Some(chunk) = nar.next().await {
        let chunk = chunk.map_err(io::Error::other)?;
        nar_size += chunk.len() as i64;
        encoder.write_all(&chunk)?;
    }
    let compressed = encoder.finish()?;
    let file_hash = Sha256::digest(&compressed).as_sri().to_string();
    Ok((compressed, file_hash, nar_size))
}

async fn upload_store_path(
    client: &connector::Client,
    cache: &str,
    store_path: &str,
    meta: PathMeta,
) -> Result<(), CliError> {
    let (compressed, file_hash, nar_size) = compress_store_path_nar(Path::new(store_path))
        .await
        .map_err(|e| CliError::file(FileAction::Read, store_path, e))?;
    let ni = Narinfo {
        store_path: store_path.to_owned(),
        url: None,
        compression: Some("zstd".to_string()),
        file_hash,
        file_size: compressed.len() as i64,
        nar_hash: meta.nar_hash_sri,
        nar_size,
        references: meta.references,
        deriver: meta.deriver,
    };
    upload_bytes(client, cache, ni, compressed).await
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
    let missing: HashSet<String> = client
        .caches()
        .find_missing_nars(&args.cache, &hashes)
        .await
        .unwrap_or_else(|e| out.fail(e))
        .into_iter()
        .collect();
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
    let mut path_upload_futures = HashMap::new();
    let ordered = order_paths_by_references(&missing_path_references);
    let mut uploads = futures::stream::iter(ordered.into_iter().filter_map(|store_path| {
        let meta = missing.remove(&store_path)?;
        let referenced_uploads: Vec<_> = missing_path_references[&store_path]
            .iter()
            .filter_map(|reference| path_upload_futures.get(reference).cloned())
            .collect();
        let (finished, upload) = oneshot::channel::<()>();
        path_upload_futures.insert(store_path.clone(), upload.shared());
        let (client, cache) = (client.clone(), args.cache.clone());
        Some(tokio::spawn(async move {
            join_all(referenced_uploads).await;
            out.step_start(format!("Uploading {store_path}"));
            upload_store_path(&client, &cache, &store_path, meta).await?;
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
    let already_in_cache: Vec<String> = present.into_iter().map(|(path, _)| path).collect();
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
        std::fs::write(&file, "nar-payload-that-compresses".repeat(8)).expect("write");
        let mut raw = Vec::new();
        let mut nar = NarByteStream::new(file.clone());
        while let Some(chunk) = nar.next().await {
            raw.extend_from_slice(&chunk.expect("chunk"));
        }

        let (compressed, file_hash, nar_size) =
            compress_store_path_nar(&file).await.expect("compress");

        let round = zstd::decode_all(io::Cursor::new(&compressed)).expect("decode");
        assert_eq!(round, raw);
        assert_eq!(nar_size, raw.len() as i64);
        assert_eq!(file_hash, Sha256::digest(&compressed).as_sri().to_string());
        assert!(file_hash.starts_with("sha256-"));
    }
}
