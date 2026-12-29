/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::refusal::CacheRefusal;
use crate::access::{Caller, can_read_store};
use crate::authorization::try_authenticate_basic;
use crate::client_ip::resolve_client_ip;
use crate::error::{ErrorCode, WebError, WebResult};
use crate::helpers::OptionExt;
use crate::resource::Resource;
use crate::store_paths::original_text;
use anyhow::Context;
use axum::http::HeaderMap;
use bytes::Bytes;
use futures::StreamExt as _;
use futures::stream::BoxStream;
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};
use gradient_core::InstanceMemory;
use gradient_db::WebDb;
use gradient_db::caches::binary_cache_lookup::BinaryCacheLookup;
use gradient_db::store_path_content_variant_reader_choice::{
    CachedPathWithSignatures, get_content_variants_served_by_binary_cache_for_store_path_hashes,
};
use gradient_graph::Demotion;
use gradient_graph::Graph;
use gradient_storage::NarSource;
use gradient_storage::NarStore;
use gradient_types::*;
use gradient_util::debounce::Debounce;
use gradient_util::http::{HttpClientForUserSuppliedUrls, UPSTREAM_CACHE_COUNT_HEADER};
use gradient_util::net::rate_limit_key_for_client_ip;
use gradient_util::nix_hash::normalize_nar_hash;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::{Semaphore, SemaphorePermit};
use uuid::Uuid;

const MAX_CACHE_FORWARD_COUNT: u8 = 2;

const UPSTREAM_LOOKUP_WAIT: Duration = Duration::from_secs(5);

static UPSTREAM_CACHE_LOOKUP_LIMITER: LazyLock<DefaultKeyedRateLimiter<IpAddr>> =
    LazyLock::new(|| {
        RateLimiter::keyed(
            Quota::per_second(NonZeroU32::new(200).unwrap_or(NonZeroU32::MIN))
                .allow_burst(NonZeroU32::new(20_000).unwrap_or(NonZeroU32::MIN)),
        )
    });

static PATH_INFO_SEMAPHORE: Semaphore = Semaphore::const_new(256);

pub(super) async fn acquire_upstream_lookup(
    client_ip: IpAddr,
) -> WebResult<SemaphorePermit<'static>> {
    let network = rate_limit_key_for_client_ip(client_ip);
    if UPSTREAM_CACHE_LOOKUP_LIMITER.check_key(&network).is_err() {
        return Err(WebError::TooManyRequests(
            ErrorCode::RATE_LIMIT_EXCEEDED,
            "Too many lookups in upstream caches came from this network. Try again in a few seconds."
                .to_owned(),
        ));
    }
    tokio::time::timeout(UPSTREAM_LOOKUP_WAIT, PATH_INFO_SEMAPHORE.acquire())
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or(WebError::CacheUnavailable {
            retry_after: UPSTREAM_LOOKUP_WAIT,
        })
}

pub(crate) fn remove_unused_client_networks() {
    UPSTREAM_CACHE_LOOKUP_LIMITER.retain_recent();
    UPSTREAM_CACHE_LOOKUP_LIMITER.shrink_to_fit();
}

async fn require_cache_auth(
    db: &WebDb,
    jwt_secret: &SecretString,
    last_used_stamps: &Debounce<Uuid>,
    headers: &HeaderMap,
    client_ip: IpAddr,
    cache: Option<MCache>,
) -> WebResult<MCache> {
    let cache = match cache {
        Some(cache) if cache.public => return Ok(cache),
        cache => cache,
    };

    let Some((user, decoded)) =
        try_authenticate_basic(db, jwt_secret, last_used_stamps, headers, client_ip).await?
    else {
        return Err(CacheRefusal::AuthenticationRequired.into());
    };
    let cache = cache.or_not_found(Resource::Cache)?;
    let api_key = decoded.api_key_context();
    let caller = Caller::from_user_and_api_key(&user, api_key);
    if can_read_store(db, caller, cache.id, api_key).await? {
        return Ok(cache);
    }
    Err(WebError::not_found(Resource::Cache))
}

pub(super) async fn content_variant_served_by_cache(
    db: &WebDb,
    cache: CacheId,
    hash: &str,
) -> WebResult<Option<MCachedPath>> {
    Ok(
        get_content_variants_served_by_binary_cache_for_store_path_hashes(
            db,
            cache,
            &[hash.to_owned()],
        )
        .await?
        .remove(hash),
    )
}

pub(super) async fn load_served_path_with_signatures(
    db: &WebDb,
    lookup: &BinaryCacheLookup,
    cache: CacheId,
    hash: &str,
) -> WebResult<CachedPathWithSignatures> {
    lookup
        .get_path_with_signatures(db, cache, hash.to_owned())
        .await?
        .or_not_found(Resource::Path)
}

pub(super) async fn get_nar_by_hash(
    db: &WebDb,
    lookup: &BinaryCacheLookup,
    serve_url: &str,
    cache: &MCache,
    mapper: &StorePathMapper,
    hash: &str,
) -> Result<NixPathInfo, WebError> {
    let served = load_served_path_with_signatures(db, lookup, cache.id, hash).await?;
    let cached_path_row = served.cached_path;

    let signature_lines: Vec<String> = [served.signature, served.previous_signing_key_signature]
        .into_iter()
        .flatten()
        .map(|signature| gradient_sources::full_signature_token(&signature, serve_url, &cache.name))
        .collect();
    if signature_lines.is_empty() {
        return Err(CacheRefusal::SignaturePending.into());
    }

    let file_hash = cached_path_row.file_hash.as_deref().map(normalize_nar_hash);
    let file_size = cached_path_row
        .file_size
        .and_then(|size| u64::try_from(size).ok());
    let nar_hash = normalize_nar_hash(&cached_path_row.nar_hash);
    let nar_size = u64::try_from(cached_path_row.nar_size)
        .map_err(|_| CacheRefusal::NotRecorded("NarSize"))?;
    let references: Vec<String> = cached_path_row
        .references
        .as_deref()
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_owned)
        .collect();

    Ok(NixPathInfo {
        store_path: original_text(mapper, cached_path_row.store_path()),
        url: format!(
            "nar/{}.nar.zst",
            original_text(mapper, cached_path_row.hash.clone())
        ),
        compression: "zstd".to_string(),
        file_hash,
        file_size,
        nar_hash,
        nar_size,
        references: references
            .into_iter()
            .map(|reference| original_text(mapper, reference))
            .collect(),
        deriver: cached_path_row
            .deriver
            .map(|deriver| original_text(mapper, deriver)),
        signature_lines,
        ca: cached_path_row.ca,
    })
}

pub(super) struct CacheContext {
    pub cache: MCache,
}

impl CacheContext {
    pub(super) async fn load(
        db: &WebDb,
        jwt_secret: &SecretString,
        memory: &InstanceMemory,
        headers: &HeaderMap,
        client_ip: IpAddr,
        cache_name: String,
    ) -> WebResult<Self> {
        let cache = memory
            .binary_cache_lookup
            .cache_by_name(db, cache_name)
            .await?;
        let cache = require_cache_auth(
            db,
            jwt_secret,
            &memory.last_used_stamps,
            headers,
            client_ip,
            cache,
        )
        .await?;

        if !cache.active {
            return Err(CacheRefusal::CacheDisabled.into());
        }

        Ok(Self { cache })
    }
}

pub(super) fn cache_client_ip(
    config: &RuntimeConfig,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
) -> IpAddr {
    let peer_ip = peer
        .map(|p| p.ip())
        .unwrap_or_else(|| IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    resolve_client_ip(headers, peer_ip, &config.network.trusted_proxies)
}

#[derive(Debug, serde::Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct JsonFlag {
    pub json: Option<String>,
}

impl JsonFlag {
    pub fn is_set(&self) -> bool {
        self.json.is_some()
    }
}

struct CountedStream<F: FnOnce(u64)> {
    inner: BoxStream<'static, anyhow::Result<Bytes>>,
    sent: u64,
    on_end: Option<F>,
}

impl<F: FnOnce(u64)> CountedStream<F> {
    fn report(&mut self) {
        if let Some(on_end) = self.on_end.take() {
            on_end(self.sent);
        }
    }
}

impl<F: FnOnce(u64) + Unpin> futures::Stream for CountedStream<F> {
    type Item = anyhow::Result<Bytes>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let polled = self.inner.poll_next_unpin(cx);
        match &polled {
            std::task::Poll::Ready(Some(Ok(bytes))) => self.sent += bytes.len() as u64,
            std::task::Poll::Ready(_) => self.report(),
            std::task::Poll::Pending => {}
        }
        polled
    }
}

impl<F: FnOnce(u64)> Drop for CountedStream<F> {
    fn drop(&mut self) {
        self.report();
    }
}

pub fn counted_stream(
    stream: BoxStream<'static, anyhow::Result<Bytes>>,
    on_end: impl FnOnce(u64) + Send + Unpin + 'static,
) -> BoxStream<'static, anyhow::Result<Bytes>> {
    CountedStream {
        inner: stream,
        sent: 0,
        on_end: Some(on_end),
    }
    .boxed()
}

pub(super) fn limit_stream_bytes(
    stream: BoxStream<'static, anyhow::Result<Bytes>>,
    max: u64,
) -> BoxStream<'static, anyhow::Result<Bytes>> {
    let mut received = 0;
    stream
        .map(move |chunk| {
            let chunk = chunk?;
            received += chunk.len() as u64;
            anyhow::ensure!(received <= max, CacheRefusal::UpstreamNarTooLarge { max });
            Ok(chunk)
        })
        .boxed()
}

pub(super) fn client_with_incremented_forward_count(
    headers: &HeaderMap,
    http: &HttpClientForUserSuppliedUrls,
) -> Option<HttpClientForUserSuppliedUrls> {
    let forwarded = headers
        .get(UPSTREAM_CACHE_COUNT_HEADER)
        .map_or(Some(0), |count| count.to_str().ok()?.parse::<u8>().ok())
        .filter(|count| *count < MAX_CACHE_FORWARD_COUNT)?;
    Some(http.with_cache_forwarded_count(forwarded + 1))
}

pub async fn fetch_nar_stream(
    nar_storage: &NarStore,
    cached_path: &MCachedPath,
    offset: u64,
) -> WebResult<(Option<u64>, BoxStream<'static, anyhow::Result<Bytes>>)> {
    let source = nar_storage
        .open(&cached_path.nar_object_storage_key, offset)
        .await
        .context("read NAR")?
        .or_not_found(Resource::Path)?;
    let (size, stream) = match source {
        NarSource::Hot(bytes) => {
            let size = bytes.len() as u64;
            (
                Some(size),
                futures::stream::once(async move {
                    let offset = usize::try_from(offset).unwrap_or(usize::MAX);
                    Ok(bytes.slice(offset.min(bytes.len())..))
                })
                .boxed(),
            )
        }
        NarSource::Stream { size, stream } => (size, stream),
    };
    Ok((size, stream))
}

#[derive(Debug, Clone, Copy)]
pub(super) struct DeleteOutcome {
    pub ref_counted_others: bool,
}

pub(super) async fn delete_nar_from_cache(
    nar_storage: &NarStore,
    graph: &Arc<Graph>,
    cache_id: CacheId,
    hash: &str,
) -> WebResult<(String, DeleteOutcome)> {
    let report = graph
        .demote(Demotion::CacheClaim {
            cache: cache_id,
            hash: hash.to_owned(),
        })
        .await
        .context("demote the cache claim")?;
    let store_path = report.store_path.or_not_found(Resource::Nar)?;
    if let Some(cached_path) = report.cached_path {
        nar_storage
            .hot()
            .invalidate(&cached_path.nar_object_storage_key);
    }

    Ok((
        store_path,
        DeleteOutcome {
            ref_counted_others: report.others_remain,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::acquire_upstream_lookup;
    use axum::http::StatusCode;
    use std::net::IpAddr;

    #[tokio::test]
    async fn one_network_cannot_use_up_the_upstream_lookups_of_another() {
        let busy: IpAddr = "2001:db8:b03:6::1".parse().expect("an address");
        let other: IpAddr = "2001:db8:b03:7::1".parse().expect("an address");

        let mut refused = None;
        for _ in 0..100_000 {
            if let Err(error) = acquire_upstream_lookup(busy).await {
                refused = Some(error.status());
                break;
            }
        }

        assert_eq!(refused, Some(StatusCode::TOO_MANY_REQUESTS));
        assert!(acquire_upstream_lookup(other).await.is_ok());
    }
}
