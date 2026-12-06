/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use async_compression::Level;
use async_compression::tokio::bufread::ZstdEncoder;
use bytes::Bytes;
use futures::Stream;
use harmonia_file_nar::NarByteStream;
use harmonia_store_path::StorePath;
use std::io;
use std::path::Path;
use tokio::io::AsyncBufRead;
use tokio_util::io::{ReaderStream, StreamReader};

const CHUNK_BUFFER_SIZE: usize = 64 * 1024;

pub fn store_path_nar_reader(
    store_dir: &Path,
    path: &StorePath,
) -> impl AsyncBufRead + Send + Unpin + 'static {
    StreamReader::new(NarByteStream::new(store_dir.join(path.to_string())))
}

pub fn store_path_to_zstd_nar(
    store_dir: &Path,
    path: &StorePath,
    zstd_level: i32,
) -> impl Stream<Item = io::Result<Bytes>> + Send + 'static {
    ReaderStream::with_capacity(
        ZstdEncoder::with_quality(
            store_path_nar_reader(store_dir, path),
            Level::Precise(zstd_level),
        ),
        CHUNK_BUFFER_SIZE,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_compression::tokio::bufread::ZstdDecoder;
    use futures::{StreamExt as _, TryStreamExt as _};
    use harmonia_utils_hash::{HashFormat as _, Sha256};
    use std::os::unix::fs::PermissionsExt as _;
    use tokio::io::{AsyncReadExt as _, BufReader};

    const HASH: &str = "ab0123456789abcdfghijklmnpqrsvwx";

    fn store_path() -> StorePath {
        StorePath::from_base_path(&format!("{HASH}-demo")).expect("store path")
    }

    fn store_with_demo_path() -> tempfile::TempDir {
        let store = tempfile::tempdir().expect("store dir");
        let root = store.path().join(format!("{HASH}-demo"));
        std::fs::create_dir(&root).expect("root");
        std::fs::write(root.join("data.txt"), b"hello nar\n".repeat(5000)).expect("file");
        let script = root.join("run.sh");
        std::fs::write(&script, b"#!/bin/sh\n").expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("mode");
        std::os::unix::fs::symlink("data.txt", root.join("link")).expect("symlink");
        store
    }

    async fn expected_nar(store: &Path) -> Vec<u8> {
        let chunks: Vec<Bytes> = NarByteStream::new(store.join(format!("{HASH}-demo")))
            .try_collect()
            .await
            .expect("reference nar");
        chunks.into_iter().flatten().collect()
    }

    async fn decompressed(store: &Path, level: i32) -> Vec<u8> {
        let compressed: Vec<Bytes> = store_path_to_zstd_nar(store, &store_path(), level)
            .try_collect()
            .await
            .expect("compressed stream");
        let compressed: Vec<u8> = compressed.into_iter().flatten().collect();
        let mut out = Vec::new();
        ZstdDecoder::new(BufReader::new(compressed.as_slice()))
            .read_to_end(&mut out)
            .await
            .expect("decompress");
        out
    }

    #[tokio::test]
    async fn zstd_nar_decompresses_to_canonical_nar() {
        let store = store_with_demo_path();
        let expected = expected_nar(store.path()).await;

        let actual = decompressed(store.path(), 1).await;

        assert_eq!(actual, expected);
        assert_eq!(
            Sha256::digest(&actual).as_sri().to_string(),
            "sha256-PyNtGUkdjDau82ArLnT/mZYELGAFwaceqQ5hR4NTA5c="
        );
    }

    #[tokio::test]
    async fn negative_level_still_round_trips() {
        let store = store_with_demo_path();
        let expected = expected_nar(store.path()).await;

        assert_eq!(decompressed(store.path(), -5).await, expected);
    }

    #[tokio::test]
    async fn missing_path_yields_not_found_error() {
        let store = tempfile::tempdir().expect("store dir");
        let mut stream = Box::pin(store_path_to_zstd_nar(store.path(), &store_path(), 1));

        let first = stream.next().await.expect("one item");

        assert_eq!(first.expect_err("error").kind(), io::ErrorKind::NotFound);
    }
}
