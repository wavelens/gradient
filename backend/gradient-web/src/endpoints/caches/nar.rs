/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::helpers::{
    CacheContext, cache_client_ip, client_with_incremented_forward_count, counted_stream,
    limit_stream_bytes,
};
use super::refusal::CacheRefusal;
use crate::api_spec::Binary;
use crate::client_ip::OptionalPeer;
use crate::endpoints::stats::record_nar_traffic;
use crate::error::{WebError, WebResult};
use crate::extractors::Path;
use crate::resource::Resource;
use crate::store_paths::stored_hash;
use anyhow::Context;
use axum::body::Body;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, header};
use axum::response::Response;
use bytes::Bytes;
use futures::stream::BoxStream;
use futures::{StreamExt as _, TryStreamExt as _};
use gradient_core::ServerState;
use gradient_core::upstream::FileLookup;
use gradient_core::upstream_source::{
    UpstreamSource, fetch_from_upstream_caches, substitution_sources,
};
use gradient_db::caches::upstream::pull_through_upstream_caches;
use gradient_db::metrics::cache_traffic::StorePathReader;
use gradient_sources::get_hash_from_url;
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
    responses((status = OK, description = "NAR stream", body = Binary, content_type = "application/x-nix-nar"), WebError)
)]
pub async fn nar(
    state: State<Arc<ServerState>>,
    OptionalPeer(peer): OptionalPeer,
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
        &state.memory.last_used_stamps,
        &headers,
        client_ip,
        cache,
    )
    .await?;

    let mapper = state.cache_mapper(ctx.cache.id);
    let effective_hash = stored_hash(&mapper, &path_hash)?;
    let (size, stream) = super::helpers::fetch_nar_stream(
        &state.web_db,
        &state.nar_storage,
        ctx.cache.id,
        &effective_hash,
    )
    .await?;

    let cache_id = ctx.cache.id;
    let served_state = Arc::clone(&state);
    let record_served = move |size: u64| {
        record_nar_traffic(&served_state.memory.cache_traffic, cache_id, size as i64);
    };
    let stream = match size {
        Some(size) => {
            record_served(size);
            stream
        }
        None => counted_stream(stream, record_served),
    };
    state
        .memory
        .cache_traffic
        .record_path_read(StorePathReader::Cache(cache_id), &effective_hash);

    nar_response(size, stream)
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
        &state.memory.last_used_stamps,
        &headers,
        client_ip,
        cache_name,
    )
    .await?;

    let upstream_caches = pull_through_upstream_caches(&state.web_db, &ctx.cache).await?;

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
