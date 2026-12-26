/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::helpers::{
    CacheContext, cache_client_ip, client_with_incremented_forward_count, counted_stream,
    fetch_nar_stream, limit_stream_bytes, load_served_path_with_signatures,
};
use super::refusal::CacheRefusal;
use crate::api_spec::Binary;
use crate::client_ip::OptionalPeer;
use crate::endpoints::exec_jobs::outputs::unsatisfiable;
use crate::endpoints::stats::record_nar_traffic;
use crate::error::{WebError, WebResult};
use crate::extractors::Path;
use crate::resource::Resource;
use crate::store_paths::stored_hash;
use anyhow::Context;
use axum::body::Body;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use bytes::Bytes;
use futures::stream::BoxStream;
use futures::{StreamExt as _, TryStreamExt as _};
use gradient_core::ServerState;
use gradient_core::upstream::FileLookup;
use gradient_core::upstream_source::{
    UpstreamSource, fetch_from_upstream_caches, substitution_sources,
};
use gradient_db::metrics::cache_traffic::StorePathReader;
use gradient_sources::get_hash_from_url;
use gradient_storage::NarStore;
use gradient_types::{MCachedPath, RuntimeConfig};
use gradient_wire::constants::PRESIGN_TTL;
use std::sync::Arc;
use uuid::Uuid;

const MAX_COMPRESSED_NAR_BYTES: u64 = 16 * 1024 * 1024 * 1024;

#[utoipa::path(
    get,
    path = "/cache/{cache}/nar/{path}",
    operation_id = "getNar",
    tag = "nix-cache",
    summary = "NAR",
    description = "Compressed NAR archive of a store path.",
    params(("cache" = String, Path), ("path" = String, Path)),
    responses(
        (status = OK, description = "NAR stream", body = Binary, content_type = "application/x-nix-nar"),
        (status = PARTIAL_CONTENT, description = "Rest of the NAR from the offset in the `Range` header", body = Binary, content_type = "application/x-nix-nar"),
        (status = TEMPORARY_REDIRECT, description = "Signed S3 URL of the NAR"),
        (status = RANGE_NOT_SATISFIABLE, description = "The range starts at or past the size"),
        WebError
    )
)]
pub async fn nar(
    state: State<Arc<ServerState>>,
    OptionalPeer(peer): OptionalPeer,
    method: Method,
    headers: HeaderMap,
    Path((cache, path)): Path<(String, String)>,
) -> WebResult<Response> {
    if !(path.ends_with(".nar") || path.contains(".nar.")) {
        return Err(WebError::not_found(Resource::Path));
    }
    let path_hash =
        get_hash_from_url(path.clone()).map_err(|_| WebError::not_found(Resource::Path))?;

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
    let effective_hash = stored_hash(&mapper, &path_hash)?;
    let cache_id = ctx.cache.id;
    let cached_path = load_served_path_with_signatures(
        &state.web_db,
        &state.memory.binary_cache_lookup,
        cache_id,
        &effective_hash,
    )
    .await?
    .cached_path;
    let stated_size = cached_path
        .file_size
        .and_then(|size| u64::try_from(size).ok());
    let offset = stated_size
        .and_then(|_| parse_range_start_offset(&headers))
        .unwrap_or(0);
    if let Some(size) = stated_size.filter(|size| offset > 0 && offset >= *size) {
        return unsatisfiable(size);
    }
    if let Some((size, url)) =
        signed_s3_redirect_url(&state.config, &state.nar_storage, &method, &cached_path).await?
    {
        let traffic = &state.memory.cache_traffic;
        record_nar_traffic(traffic, cache_id, (size - offset) as i64);
        traffic.record_path_read(StorePathReader::Cache(cache_id), &effective_hash);
        let location = [(header::LOCATION, url)];
        return Ok((StatusCode::TEMPORARY_REDIRECT, location).into_response());
    }
    let (size, stream) = fetch_nar_stream(&state.nar_storage, &cached_path, offset).await?;

    let served_state = Arc::clone(&state);
    let record_served = move |size: u64| {
        record_nar_traffic(&served_state.memory.cache_traffic, cache_id, size as i64);
    };
    let stream = match size {
        Some(size) => {
            record_served(size.saturating_sub(offset));
            stream
        }
        None => counted_stream(stream, record_served),
    };
    state
        .memory
        .cache_traffic
        .record_path_read(StorePathReader::Cache(cache_id), &effective_hash);

    let mut response = match size {
        Some(size) if offset > 0 => nar_partial_response(offset, size, stream)?,
        size => nar_response(size, stream)?,
    };
    if size.is_some() && stated_size.is_some() {
        response
            .headers_mut()
            .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    Ok(response)
}

fn parse_range_start_offset(headers: &HeaderMap) -> Option<u64> {
    if headers.contains_key(header::IF_RANGE) {
        return None;
    }
    let range = headers.get(header::RANGE)?.to_str().ok()?;
    let start = range.strip_prefix("bytes=")?.strip_suffix('-')?;
    start.parse().ok()
}

async fn signed_s3_redirect_url(
    config: &RuntimeConfig,
    nar_storage: &NarStore,
    method: &Method,
    cached_path: &MCachedPath,
) -> WebResult<Option<(u64, String)>> {
    let enabled = config
        .s3
        .as_ref()
        .is_some_and(|s3| s3.redirect_to_signed_url);
    let size = cached_path
        .file_size
        .and_then(|size| u64::try_from(size).ok());
    let Some(size) =
        size.filter(|size| enabled && method == Method::GET && !nar_storage.hot().admits(*size))
    else {
        return Ok(None);
    };
    let url = nar_storage
        .presigned_get_url(&cached_path.nar_object_storage_key, PRESIGN_TTL)
        .await
        .context("sign the S3 URL of a NAR")?;
    Ok(url.map(|url| {
        (
            size,
            url.as_full_url_with_access_credential_query().to_owned(),
        )
    }))
}

fn nar_partial_response(
    offset: u64,
    size: u64,
    stream: BoxStream<'static, anyhow::Result<Bytes>>,
) -> WebResult<Response> {
    let rest = size
        .checked_sub(offset)
        .context("the NAR in storage ends before the requested range")?;
    let mut response = nar_response(Some(rest), stream)?;
    *response.status_mut() = StatusCode::PARTIAL_CONTENT;
    let range = format!("bytes {offset}-{}/{size}", size - 1);
    response.headers_mut().insert(
        header::CONTENT_RANGE,
        HeaderValue::from_str(&range).context("build the Content-Range header")?,
    );
    Ok(response)
}

#[utoipa::path(
    get,
    path = "/cache/{cache}/nar/upstream/{upstream_id}/{path}",
    operation_id = "getUpstreamNar",
    tag = "nix-cache",
    summary = "Upstream NAR",
    description = "Streams a NAR from an upstream of the cache. Any upstream serving the same path is tried when the named one is gone.",
    params(("cache" = String, Path), ("upstream_id" = Uuid, Path), ("path" = String, Path)),
    responses((status = OK, description = "NAR stream", body = Binary, content_type = "application/x-nix-nar"), WebError)
)]
pub async fn upstream_nar(
    state: State<Arc<ServerState>>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    Path((cache_name, upstream_id, path)): Path<(String, Uuid, String)>,
    RawQuery(query): RawQuery,
) -> WebResult<Response> {
    let client_ip = cache_client_ip(&state.config, &headers, peer);
    let ctx = CacheContext::load(
        &state.web_db,
        &state.jwt_secret,
        &state.memory,
        &headers,
        client_ip,
        cache_name,
    )
    .await?;

    let upstream_caches = state
        .memory
        .binary_cache_lookup
        .upstream_caches_for_passed_paths(&state.web_db, &ctx.cache)
        .await?;

    let sources = named_first(
        substitution_sources(&upstream_caches, &state.config.secrets.crypt_file).await,
        upstream_id,
    );
    if sources.is_empty() {
        return Err(WebError::not_found(Resource::Upstream));
    }

    let upstream_path = upstream_nar_path(&path, query.as_deref())?;
    let Some(http) =
        client_with_incremented_forward_count(&headers, &state.user_supplied_url_http_client)
    else {
        return Err(WebError::not_found(Resource::NarInUpstream));
    };
    let object = match fetch_from_upstream_caches(&http, &sources, &upstream_path, None).await {
        FileLookup::Found(object) => object,
        FileLookup::NotFoundUpstream => {
            return Err(WebError::not_found(Resource::NarInUpstream));
        }
        FileLookup::Unavailable { retry_after } => {
            return Err(WebError::CacheUnavailable { retry_after });
        }
    };
    if object
        .content_length
        .is_some_and(|size| size > MAX_COMPRESSED_NAR_BYTES)
    {
        return Err(CacheRefusal::UpstreamNarTooLarge {
            max: MAX_COMPRESSED_NAR_BYTES,
        }
        .into());
    }

    let cache_id = ctx.cache.id;
    let body = object.body.map_err(anyhow::Error::from).boxed();
    let stream = counted_stream(
        limit_stream_bytes(body, MAX_COMPRESSED_NAR_BYTES),
        move |sent| {
            record_nar_traffic(
                &state.memory.cache_traffic,
                cache_id,
                i64::try_from(sent).unwrap_or(i64::MAX),
            );
        },
    );
    nar_response(object.content_length, stream)
}

fn nar_response(
    size: Option<u64>,
    stream: BoxStream<'static, anyhow::Result<Bytes>>,
) -> WebResult<Response> {
    let mut response = Response::builder()
        .header(header::CONTENT_TYPE, "application/x-nix-nar")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if let Some(size) = size {
        response = response.header(header::CONTENT_LENGTH, size);
    }
    response
        .body(Body::from_stream(stream))
        .context("build response")
        .map_err(Into::into)
}

/// A client is caching a narinfo and never refetching it. Removing an upstream row must not 404
/// every narinfo naming it. The NAR file is content-addressed. Any upstream of this cache serving
/// the path is serving the same bytes.
fn named_first(sources: Vec<UpstreamSource>, named: Uuid) -> Vec<UpstreamSource> {
    let (mut ordered, rest): (Vec<_>, Vec<_>) = sources
        .into_iter()
        .partition(|s| s.id.into_inner() == named);
    for source in rest {
        if !ordered.iter().any(|o| o.url == source.url) {
            ordered.push(source);
        }
    }
    ordered
}

/// axum's `{*path}` capture is dropping the query. Hash-routed upstreams like
/// `cache.nixos-cuda.org` need `?hash=<storehash>` and answer 404 without it.
fn upstream_nar_path(path: &str, query: Option<&str>) -> Result<String, CacheRefusal> {
    let file = path
        .strip_prefix("nar/")
        .ok_or(CacheRefusal::InvalidNarFilePath)?;
    if !file.split('/').all(is_valid_nar_path_segment) {
        return Err(CacheRefusal::InvalidNarFilePath);
    }
    match query.filter(|query| !query.is_empty()) {
        None => Ok(path.to_owned()),
        Some(query)
            if query.strip_prefix("hash=").is_some_and(|hash| {
                !hash.is_empty() && hash.bytes().all(|b| b.is_ascii_alphanumeric())
            }) =>
        {
            Ok(format!("{path}?{query}"))
        }
        Some(_) => Err(CacheRefusal::InvalidNarFilePath),
    }
}

fn is_valid_nar_path_segment(segment: &str) -> bool {
    !matches!(segment, "" | "." | "..")
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_types::MCacheUpstream;

    fn upstream_row(id: u128, url: Option<&str>) -> MCacheUpstream {
        MCacheUpstream {
            id: gradient_types::ids::CacheUpstreamId::new(uuid::Uuid::from_u128(id)),
            url: url.map(str::to_owned),
            ..Default::default()
        }
    }

    async fn upstream_bases(rows: &[MCacheUpstream], named: Uuid) -> Vec<String> {
        named_first(
            substitution_sources(rows, "/nonexistent/gradient-crypt").await,
            named,
        )
        .into_iter()
        .map(|s| s.url.to_string())
        .collect()
    }

    #[tokio::test]
    async fn a_write_only_upstream_is_never_proxied() {
        let rows = vec![
            MCacheUpstream {
                mode: gradient_entity::project_cache::CacheSubscriptionMode::WriteOnly,
                ..upstream_row(1, Some("https://push.example"))
            },
            upstream_row(2, Some("https://b.example")),
        ];

        assert_eq!(
            upstream_bases(&rows, uuid::Uuid::from_u128(1)).await,
            vec!["https://b.example"]
        );
    }

    #[tokio::test]
    async fn the_named_upstream_is_tried_first() {
        let rows = vec![
            upstream_row(1, Some("https://a.example")),
            upstream_row(2, Some("https://b.example")),
        ];

        let bases = upstream_bases(&rows, uuid::Uuid::from_u128(2)).await;

        assert_eq!(bases, vec!["https://b.example", "https://a.example"]);
    }

    #[tokio::test]
    async fn a_deleted_upstream_falls_back_to_the_rest() {
        let rows = vec![
            upstream_row(1, Some("https://a.example")),
            upstream_row(2, Some("https://b.example")),
        ];

        let bases = upstream_bases(&rows, uuid::Uuid::from_u128(99)).await;

        assert_eq!(bases, vec!["https://a.example", "https://b.example"]);
    }

    #[tokio::test]
    async fn upstream_caches_without_a_url_are_skipped() {
        let rows = vec![
            upstream_row(1, None),
            upstream_row(2, Some("https://b.example")),
        ];

        assert_eq!(
            upstream_bases(&rows, uuid::Uuid::from_u128(1)).await,
            vec!["https://b.example"]
        );
        assert!(
            upstream_bases(&[upstream_row(1, None)], uuid::Uuid::from_u128(1))
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn the_named_upstream_is_not_tried_twice() {
        let rows = vec![
            upstream_row(1, Some("https://a.example")),
            upstream_row(2, Some("https://a.example")),
        ];

        assert_eq!(
            upstream_bases(&rows, uuid::Uuid::from_u128(1)).await,
            vec!["https://a.example"]
        );
    }

    #[test]
    fn upstream_nar_path_forwards_query_string() {
        assert_eq!(
            upstream_nar_path("nar/0njia.nar", Some("hash=6713ipl")).unwrap(),
            "nar/0njia.nar?hash=6713ipl"
        );
        assert_eq!(upstream_nar_path("nar/x.nar", None).unwrap(), "nar/x.nar");
        assert_eq!(
            upstream_nar_path("nar/x.nar", Some("")).unwrap(),
            "nar/x.nar"
        );
    }

    #[test]
    fn upstream_nar_path_refuses_query_other_than_store_hash() {
        for query in [
            "hash=",
            "hash=6713ipl&list=1",
            "list=1",
            "hash=6713ipl%26list",
            "response-content-type=text/html",
        ] {
            assert!(
                upstream_nar_path("nar/0njia.nar", Some(query)).is_err(),
                "{query}"
            );
        }
    }

    #[test]
    fn upstream_nar_path_stays_below_nar() {
        for path in [
            "",
            "nar/",
            "latest/meta-data",
            "nar/../admin",
            "nar//x",
            "nar/./x",
            "nar/%2e%2e/admin",
            "nar/..\\admin",
            "nar/\\admin.nar",
            "nar/x.nar?hash=y",
        ] {
            assert!(upstream_nar_path(path, None).is_err(), "{path}");
        }
    }
}
