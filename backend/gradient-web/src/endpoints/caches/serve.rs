/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::helpers::{
    CacheContext, cache_client_ip, fetch_nar_stream, load_served_path_with_signatures,
};
use crate::api_spec::Binary;
use crate::client_ip::OptionalPeer;
use crate::endpoints::acquire_file_download_slot;
use crate::error::{WebError, WebResult};
use crate::extractors::Path;
use crate::resource::Resource;
use crate::store_paths::stored_hash;
use anyhow::Context;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::Response;
use gradient_core::ServerState;
use gradient_storage::nar_extract::{ExtractError, Extracted, extract_path_from_reader};
use gradient_storage::nar_reader::nar_reader_from_stream;
use std::sync::Arc;

fn hardened(builder: axum::http::response::Builder) -> axum::http::response::Builder {
    crate::endpoints::untrusted_content_headers()
        .into_iter()
        .fold(builder, |b, (name, value)| b.header(name, value))
}

#[utoipa::path(
    get,
    path = "/cache/{cache}/serve/{hash}/{path}",
    operation_id = "serveNarFile",
    tag = "nix-cache",
    summary = "Serve file",
    description = "A single file of a NAR (content type from the file name), or a directory as `tar.zst`. Responses carry sandboxing headers.",
    params(("cache" = String, Path), ("hash" = String, Path), ("path" = String, Path)),
    responses((status = OK, description = "File or directory archive", content((Binary = "application/octet-stream"), (Binary = "application/zstd"))), WebError)
)]
pub async fn serve(
    state: State<Arc<ServerState>>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    Path((cache, hash, rel_path)): Path<(String, String, String)>,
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

    match extract_path_from_reader(reader, &rel_path, slot).await {
        Ok(Extracted::File { contents, size, .. }) => {
            let ct = mime_guess::from_path(&rel_path).first_or_octet_stream();
            // The path and guessed type are build-controlled. An `.html` or `.svg` would render
            // inline on the origin holding the session cookie unless sandboxed into an opaque
            // origin first.
            hardened(Response::builder())
                .header(
                    header::CONTENT_TYPE,
                    HeaderValue::from_str(ct.as_ref())
                        .unwrap_or(HeaderValue::from_static("application/octet-stream")),
                )
                .header(header::CONTENT_LENGTH, size)
                .body(Body::from_stream(contents))
                .context("build response")
                .map_err(Into::into)
        }
        Ok(Extracted::Directory { tar_zst }) => {
            let basename = rel_path
                .rsplit('/')
                .find(|s| !s.is_empty())
                .unwrap_or("dir");
            let disp = format!("attachment; filename=\"{}.tar.zst\"", basename);
            hardened(Response::builder())
                .header(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/zstd"),
                )
                .header(
                    header::CONTENT_DISPOSITION,
                    HeaderValue::from_str(&disp).unwrap_or(HeaderValue::from_static("attachment")),
                )
                .body(Body::from_stream(tar_zst))
                .context("build response")
                .map_err(Into::into)
        }
        Err(ExtractError::NotFound) => Err(WebError::not_found(Resource::Path)),
        Err(ExtractError::Io(e)) => Err(anyhow::anyhow!("NAR extraction failed: {}", e).into()),
    }
}
