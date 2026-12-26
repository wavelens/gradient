/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::helpers::{
    CacheContext, cache_client_ip, fetch_nar_stream, load_served_path_with_signatures,
};
use crate::client_ip::OptionalPeer;
use crate::endpoints::acquire_file_download_slot;
use crate::error::{WebError, WebResult};
use crate::extractors::Path;
use crate::store_paths::stored_hash;
use anyhow::Context as _;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::StreamExt as _;
use gradient_core::ServerState;
use gradient_storage::nar_extract::{
    DOWNLOAD_CHUNK_BYTES, send_chunk_with_timeout, stream_byte_chunks,
};
use gradient_storage::nar_reader::{nar_reader_from_stream, parse_nar_with_path_limit};
use harmonia_file_nar::archive::NarEvent;
use serde::Serialize;
use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use tokio::io::AsyncRead;
use tokio::sync::mpsc;

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct NarList {
    version: u16,
    root: FileTree,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum FileTree {
    Regular {
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        executable: bool,
        size: u64,
        #[serde(rename = "narOffset")]
        nar_offset: Option<u64>,
    },
    Symlink {
        target: String,
    },
    #[expect(
        dead_code,
        reason = "this schema documents the JSON of a nested directory"
    )]
    Directory {
        #[schema(no_recursion)]
        entries: BTreeMap<String, Box<FileTree>>,
    },
}

#[utoipa::path(
    get,
    path = "/cache/{cache}/ls/{hash}",
    operation_id = "getNarListing",
    tag = "nix-cache",
    summary = "NAR listing",
    description = "File tree of a NAR in the nix-serve `.ls` v1 schema.",
    params(("cache" = String, Path), ("hash" = String, Path)),
    responses((status = OK, description = "NAR listing", body = NarList), WebError)
)]
pub async fn ls(
    state: State<Arc<ServerState>>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    Path((cache, hash)): Path<(String, String)>,
) -> WebResult<Response> {
    let client_ip = cache_client_ip(&state.config, &headers, peer);
    let ctx = CacheContext::load(
        &state.web_db,
        &state.jwt_secret,
        &state.memory,
        &headers,
        client_ip,
        cache,
    )
    .await?;
    let mapper = state.cache_mapper(ctx.cache.id);
    let stored = stored_hash(&mapper, &hash)?;
    let slot = acquire_file_download_slot(&state.memory.file_downloads, client_ip).await?;
    let served = load_served_path_with_signatures(
        &state.web_db,
        &state.memory.binary_cache_lookup,
        ctx.cache.id,
        &stored,
    )
    .await?;
    let (_size, stream) = fetch_nar_stream(&state.nar_storage, &served.cached_path, 0).await?;
    let reader = nar_reader_from_stream(stream);

    let mut listing = stream_byte_chunks(move |chunks| async move {
        let _slot = slot;
        write_listing_json(reader, &chunks).await
    });

    let first = listing.next().await.transpose().context("walk the NAR")?;
    let body = Body::from_stream(futures::stream::iter(first.map(Ok)).chain(listing));
    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}

async fn write_listing_json<R>(reader: R, chunks: &mpsc::Sender<Bytes>) -> io::Result<()>
where
    R: AsyncRead + Unpin,
{
    let mut events = parse_nar_with_path_limit(reader);
    let mut json = br#"{"version":1,"root":"#.to_vec();
    let mut open_directories_have_entries: Vec<bool> = Vec::new();

    while let Some(event) = events.next().await {
        let event = event?;
        if let NarEvent::File { name, .. }
        | NarEvent::Symlink { name, .. }
        | NarEvent::StartDirectory { name } = &event
            && let Some(has_entries) = open_directories_have_entries.last_mut()
        {
            if std::mem::replace(has_entries, true) {
                json.push(b',');
            }
            serde_json::to_writer(&mut json, bytes_to_str(name)?)?;
            json.push(b':');
        }
        match event {
            NarEvent::File {
                executable,
                size,
                mut reader,
                ..
            } => {
                tokio::io::copy(&mut reader, &mut tokio::io::sink()).await?;
                let node = FileTree::Regular {
                    executable,
                    size,
                    nar_offset: None,
                };
                serde_json::to_writer(&mut json, &node)?;
            }
            NarEvent::Symlink { target, .. } => {
                let node = FileTree::Symlink {
                    target: bytes_to_str(&target)?.to_owned(),
                };
                serde_json::to_writer(&mut json, &node)?;
            }
            NarEvent::StartDirectory { .. } => {
                json.extend_from_slice(br#"{"type":"directory","entries":{"#);
                open_directories_have_entries.push(false);
            }
            NarEvent::EndDirectory => {
                json.extend_from_slice(b"}}");
                open_directories_have_entries.pop();
            }
        }
        if json.len() >= DOWNLOAD_CHUNK_BYTES {
            send_chunk_with_timeout(chunks, std::mem::take(&mut json).into()).await?;
        }
    }

    json.push(b'}');
    send_chunk_with_timeout(chunks, json.into()).await
}

fn bytes_to_str(bytes: &Bytes) -> io::Result<&str> {
    std::str::from_utf8(bytes).map_err(|e| io::Error::other(format!("non-UTF-8 entry name: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::TryStreamExt as _;

    async fn listing_of(directory: &std::path::Path) -> serde_json::Value {
        let nar = harmonia_file_nar::NarByteStream::new(directory.to_path_buf());
        let json: Vec<Bytes> = stream_byte_chunks(|chunks| async move {
            write_listing_json(tokio_util::io::StreamReader::new(nar), &chunks).await
        })
        .try_collect()
        .await
        .expect("the listing is written");
        serde_json::from_slice(&json.concat()).expect("the listing is JSON")
    }

    #[tokio::test]
    async fn listing_has_every_entry_with_its_type() {
        let directory = tempfile::tempdir().expect("tempdir");
        let root = directory.path();
        std::fs::create_dir_all(root.join("bin/empty")).expect("directories");
        std::fs::write(root.join("bin/tool"), b"12345").expect("file");
        std::fs::write(root.join("quote\".txt"), b"").expect("file");
        std::os::unix::fs::symlink("bin/tool", root.join("link")).expect("symlink");

        assert_eq!(
            listing_of(root).await,
            serde_json::json!({
                "version": 1,
                "root": {"type": "directory", "entries": {
                    "bin": {"type": "directory", "entries": {
                        "empty": {"type": "directory", "entries": {}},
                        "tool": {"type": "regular", "size": 5, "narOffset": null},
                    }},
                    "link": {"type": "symlink", "target": "bin/tool"},
                    "quote\".txt": {"type": "regular", "size": 0, "narOffset": null},
                }},
            })
        );
    }

    #[tokio::test]
    async fn listing_of_a_nar_without_an_end_is_an_error() {
        let mut nar = Vec::new();
        for token in ["nix-archive-1", "(", "type", "directory"] {
            nar.extend((token.len() as u64).to_le_bytes());
            nar.extend(token.as_bytes());
            nar.resize(nar.len().next_multiple_of(8), 0);
        }
        let chunks: io::Result<Vec<Bytes>> = stream_byte_chunks(|chunks| async move {
            write_listing_json(io::Cursor::new(nar), &chunks).await
        })
        .try_collect()
        .await;
        assert!(chunks.is_err());
    }
}
