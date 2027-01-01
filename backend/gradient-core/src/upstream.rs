/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

use governor::{DefaultDirectRateLimiter, Quota, RateLimiter};
use gradient_util::sync::Mutex;
use sea_orm::ConnectionTrait;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use gradient_db::caches::upstream::{UpstreamAccum, UpstreamEndpoint};
use gradient_db::caches::upstream_narinfo::{
    NARINFO_CACHE_LIFETIME, StoredNarinfoAnswer, fresh_upstream_narinfo_answers,
    store_upstream_narinfo_answers,
};
use gradient_entity::StorePathError;
use gradient_types::ids::CacheUpstreamId;
use gradient_types::{
    NixPathInfo, OriginalStorePath, StorePath, StorePathMapper, parse_narinfo_body,
};
use gradient_util::http::{
    HttpClientForUserSuppliedUrls, HttpProtocolSelection, HttpUpstreamCredential,
    read_response_body_with_limit,
};
use gradient_util::http_base_url::ValidatedHttpBaseUrl;
use gradient_util::http_validation::{DestinationUrlRejectedError, HostHasNoAllowedAddressError};
use gradient_wire::types::CachedPath;

use crate::upstream_source::send_failure_reason;

const MAX_UPSTREAM_NARINFO_RESPONSE_BYTES: usize = 1024 * 1024;

async fn read_upstream_narinfo_body(response: reqwest::Response) -> Option<String> {
    let body = read_response_body_with_limit(response, MAX_UPSTREAM_NARINFO_RESPONSE_BYTES)
        .await
        .ok()?;
    String::from_utf8(body).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleKind {
    Hit,
    Miss,
    Error,
}

#[derive(Debug, Clone)]
pub struct ProbeSample {
    pub upstream: CacheUpstreamId,
    pub latency_ms: f64,
    pub kind: SampleKind,
}

pub(crate) const TRIP_AFTER: u32 = 8;

const BREAKER_COOLDOWN: Duration = Duration::from_secs(60);

const OFFLINE_AFTER: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Default, Clone)]
struct Breaker {
    consecutive_errors: u32,
    open_until: Option<Instant>,
    failing_since: Option<Instant>,
    last_answer_at: Option<Instant>,
    last_warned_outbound_address_refusal: Option<String>,
}

/// Transport failures and error statuses count toward a trip. 403, 404, and 410 never count. Caches
/// that accept connections but never respond are the expensive case. Failures count only for
/// requests that were sent after the last response. Slow requests on a healthy cache complete one at
/// a time at the end.
#[derive(Debug, Default)]
pub struct UpstreamBreakers {
    inner: Mutex<HashMap<CacheUpstreamId, Breaker>>,
}

impl UpstreamBreakers {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn allows(&self, id: CacheUpstreamId) -> bool {
        self.allows_at(id, Instant::now())
    }

    pub fn record(&self, id: CacheUpstreamId, kind: SampleKind, sent_at: Instant) -> bool {
        self.record_at(id, kind, sent_at, Instant::now())
    }

    pub fn allows_at(&self, id: CacheUpstreamId, now: Instant) -> bool {
        let mut guard = self.inner.lock();
        match guard.get_mut(&id) {
            Some(b) => match b.open_until {
                Some(until) if now < until => false,
                Some(_) => {
                    b.open_until = None;
                    true
                }
                None => true,
            },
            None => true,
        }
    }

    pub fn cooldown_ends_at(&self, id: CacheUpstreamId) -> Option<Instant> {
        let now = Instant::now();
        self.inner
            .lock()
            .get(&id)
            .and_then(|b| b.open_until)
            .filter(|until| now < *until)
    }

    fn is_offline_at(&self, id: CacheUpstreamId, now: Instant) -> bool {
        self.inner
            .lock()
            .get(&id)
            .and_then(|b| b.failing_since)
            .is_some_and(|since| now.saturating_duration_since(since) >= OFFLINE_AFTER)
    }

    pub fn record_at(
        &self,
        id: CacheUpstreamId,
        kind: SampleKind,
        sent_at: Instant,
        now: Instant,
    ) -> bool {
        let mut guard = self.inner.lock();
        let b = guard.entry(id).or_default();
        match kind {
            SampleKind::Hit | SampleKind::Miss => {
                b.consecutive_errors = 0;
                b.open_until = None;
                b.failing_since = None;
                b.last_answer_at = Some(now);
                b.last_warned_outbound_address_refusal = None;
                false
            }
            SampleKind::Error if b.last_answer_at.is_some_and(|answered| sent_at < answered) => {
                false
            }
            SampleKind::Error => {
                b.consecutive_errors = b.consecutive_errors.saturating_add(1);
                if b.consecutive_errors < TRIP_AFTER {
                    return false;
                }
                b.open_until = Some(now + BREAKER_COOLDOWN);
                let outage_started = b.failing_since.is_none();
                b.failing_since.get_or_insert(now);
                outage_started
            }
        }
    }

    pub fn record_refusal_reason_and_return_whether_it_is_new(
        &self,
        id: CacheUpstreamId,
        reason: &str,
    ) -> bool {
        let mut guard = self.inner.lock();
        let b = guard.entry(id).or_default();
        if b.last_warned_outbound_address_refusal.as_deref() == Some(reason) {
            return false;
        }
        b.last_warned_outbound_address_refusal = Some(reason.to_owned());
        true
    }
}

enum UpstreamCacheFetchRefusalWarningKind {
    HostHasNoAllowedAddress,
    UrlOrRedirectToForbiddenAddressOrUnfollowedRedirect,
}

fn outbound_address_refusal_kind_and_text_from_request_error(
    error: &(dyn std::error::Error + 'static),
) -> Option<(UpstreamCacheFetchRefusalWarningKind, String)> {
    let mut source = Some(error);
    while let Some(current) = source {
        if let Some(refusal) = current.downcast_ref::<HostHasNoAllowedAddressError>() {
            return Some((
                UpstreamCacheFetchRefusalWarningKind::HostHasNoAllowedAddress,
                refusal.to_string(),
            ));
        }
        if let Some(refusal) = current.downcast_ref::<DestinationUrlRejectedError>() {
            let kind = match refusal {
                DestinationUrlRejectedError::HostHasNoAllowedAddress(_) => {
                    UpstreamCacheFetchRefusalWarningKind::HostHasNoAllowedAddress
                }
                _ => UpstreamCacheFetchRefusalWarningKind::UrlOrRedirectToForbiddenAddressOrUnfollowedRedirect,
            };
            return Some((kind, refusal.to_string()));
        }
        source = current.source();
    }
    None
}

fn warn_once_per_upstream_until_refusal_reason_changes_that_outbound_address_rule_refused_fetch(
    upstream: CacheUpstreamId,
    url: &ValidatedHttpBaseUrl,
    error: &(dyn std::error::Error + 'static),
) {
    let Some((kind, reason)) = outbound_address_refusal_kind_and_text_from_request_error(error)
    else {
        return;
    };
    if !breakers().record_refusal_reason_and_return_whether_it_is_new(upstream, &reason) {
        return;
    }
    let host = cache_url_host(url);
    match kind {
        UpstreamCacheFetchRefusalWarningKind::HostHasNoAllowedAddress => tracing::warn!(
            %upstream,
            %host,
            %reason,
            "The server refused to fetch from this upstream cache. The host name does not resolve, or every address it resolves to is a private address or an address of the server itself. An admin can add a trusted internal host to setting `outbound.allowed_non_public_network_targets` (NixOS module option `outbound.allowedNonPublicNetworkTargets`); a name that does not resolve needs a DNS fix. The server logs this warning again only when the reason changes."
        ),
        UpstreamCacheFetchRefusalWarningKind::UrlOrRedirectToForbiddenAddressOrUnfollowedRedirect => tracing::warn!(
            %upstream,
            %host,
            %reason,
            "The server refused to fetch from this upstream cache. The URL or a redirect names a private address, an address of the server itself or `localhost`, or a redirect that the server does not follow; the field `reason` names which. An admin can add a trusted internal host to setting `outbound.allowed_non_public_network_targets` (NixOS module option `outbound.allowedNonPublicNetworkTargets`). The server logs this warning again only when the reason changes."
        ),
    }
}

fn cache_url_host(url: &ValidatedHttpBaseUrl) -> String {
    reqwest::Url::parse(url.as_str())
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .unwrap_or_default()
}

pub(crate) fn record_request_outcome(
    upstream: CacheUpstreamId,
    url: &ValidatedHttpBaseUrl,
    kind: SampleKind,
    sent_at: Instant,
    failure_reason: &str,
) {
    if breakers().record(upstream, kind, sent_at) {
        tracing::warn!(
            %upstream,
            host = %cache_url_host(url),
            reason = failure_reason,
            "The server paused requests to this upstream cache after repeated failures. Builds that look for outputs in this cache wait for a cache response. The last failure is in field `reason`. The server can log this warning again, only after a cache response in the meantime."
        );
    }
}

async fn request_narinfo(
    http: &HttpClientForUserSuppliedUrls,
    upstream: CacheUpstreamId,
    url: &ValidatedHttpBaseUrl,
    http1_only: bool,
    credential: Option<&HttpUpstreamCredential>,
    hash: &str,
    timeout: Duration,
) -> Result<reqwest::Response, String> {
    let request = http
        .download_get_request_builder(
            &url.append_api_path_to_base_url(&format!("{hash}.narinfo")),
            HttpProtocolSelection::select_http_protocol_from_cache_row(http1_only),
            credential,
        )
        .map_err(|error| {
            warn_once_per_upstream_until_refusal_reason_changes_that_outbound_address_rule_refused_fetch(upstream, url, &error);
            error.to_string()
        })?;
    request.timeout(timeout).send().await.map_err(|error| {
        warn_once_per_upstream_until_refusal_reason_changes_that_outbound_address_rule_refused_fetch(upstream, url, &error);
        send_failure_reason(&error.without_url())
    })
}

pub fn breakers() -> &'static UpstreamBreakers {
    static BREAKERS: OnceLock<UpstreamBreakers> = OnceLock::new();
    BREAKERS.get_or_init(UpstreamBreakers::new)
}

const FIRST_ROUND_ALL_CACHES_LIMIT: usize = 4;

pub fn order_endpoints(eps: &mut [UpstreamEndpoint]) {
    eps.sort_by(|a, b| {
        let ha = a.hit_rate.unwrap_or(f64::NEG_INFINITY);
        let hb = b.hit_rate.unwrap_or(f64::NEG_INFINITY);
        b.never_copy_to_cache
            .cmp(&a.never_copy_to_cache)
            .then_with(|| hb.partial_cmp(&ha).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| {
                let la = a.avg_latency_ms.unwrap_or(f64::INFINITY);
                let lb = b.avg_latency_ms.unwrap_or(f64::INFINITY);
                la.partial_cmp(&lb).unwrap_or(std::cmp::Ordering::Equal)
            })
    });
}

pub fn select_best_hit(
    results: Vec<(&UpstreamEndpoint, f64, Option<VerifiedPath>)>,
) -> Option<VerifiedPath> {
    results
        .into_iter()
        .filter_map(|(ep, latency, hit)| hit.map(|hit| (!ep.never_copy_to_cache, latency, hit)))
        .min_by(|x, y| {
            x.0.cmp(&y.0)
                .then_with(|| x.1.partial_cmp(&y.1).unwrap_or(std::cmp::Ordering::Equal))
        })
        .map(|(_, _, hit)| hit)
}

pub fn fold_samples(samples: &[ProbeSample], into: &mut HashMap<CacheUpstreamId, UpstreamAccum>) {
    for s in samples {
        let acc = into.entry(s.upstream).or_default();
        match s.kind {
            SampleKind::Hit => acc.record_hit(s.latency_ms),
            SampleKind::Miss => acc.record_miss(s.latency_ms),
            SampleKind::Error => acc.record_error(s.latency_ms),
        }
    }
}

const PROBE_TIMEOUT_SECS: u64 = 2;
const PROBE_TIMEOUT: Duration = Duration::from_secs(PROBE_TIMEOUT_SECS);
const BATCH_WINDOW: usize = 256;
const PERMIT_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const NARINFO_FLUSH_BATCH_SIZE: usize = 64;

pub struct ProbeResult {
    pub best: Option<VerifiedPath>,
    pub samples: Vec<ProbeSample>,
    pub missed_upstreams: Vec<CacheUpstreamId>,
    pub unanswered: Vec<CacheUpstreamId>,
}

impl ProbeResult {
    /// A miss is final only once every upstream has answered. A timeout, an error or a tripped
    /// breaker is no answer, and the path is to be asked again rather than built.
    fn settle(
        best: Option<VerifiedPath>,
        samples: Vec<ProbeSample>,
        missed_upstreams: Vec<CacheUpstreamId>,
        tripped: Vec<CacheUpstreamId>,
        failed_upstreams: Vec<CacheUpstreamId>,
    ) -> Self {
        let unanswered = if best.is_some() {
            Vec::new()
        } else {
            tripped.into_iter().chain(failed_upstreams).collect()
        };
        Self {
            best,
            samples,
            missed_upstreams,
            unanswered,
        }
    }
}

type PendingNarinfoRequests =
    HashMap<(CacheUpstreamId, String), watch::Receiver<Option<SharedProbeOutcome>>>;

#[derive(Debug, Clone)]
struct SharedProbeOutcome {
    latency_ms: f64,
    kind: SampleKind,
    hit: Option<(CachedPath, String)>,
    request_sent: bool,
}

struct InFlightSlotGuard {
    limits: Arc<UpstreamQueryLimits>,
    key: Option<(CacheUpstreamId, String)>,
}

impl Drop for InFlightSlotGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.limits.in_flight.lock().remove(&key);
        }
    }
}

#[derive(Debug)]
pub struct UpstreamQueryLimits {
    shared: Arc<Semaphore>,
    mass_query_permits: usize,
    narinfo_request_timeout: Duration,
    per_upstream: Mutex<HashMap<CacheUpstreamId, Arc<Semaphore>>>,
    in_flight: Mutex<PendingNarinfoRequests>,
}

impl UpstreamQueryLimits {
    pub fn new(shared_permits: usize, mass_query_permits: usize) -> Self {
        Self {
            shared: Arc::new(Semaphore::new(shared_permits)),
            mass_query_permits,
            narinfo_request_timeout: PROBE_TIMEOUT,
            per_upstream: Mutex::default(),
            in_flight: Mutex::default(),
        }
    }

    pub fn with_narinfo_timeout(mut self, timeout: Duration) -> Self {
        self.narinfo_request_timeout = timeout;
        self
    }

    pub fn lookup_semaphore(&self, endpoint: &UpstreamEndpoint) -> Arc<Semaphore> {
        if !endpoint.want_mass_query || endpoint.http1_only {
            return Arc::clone(&self.shared);
        }
        Arc::clone(
            self.per_upstream
                .lock()
                .entry(endpoint.id)
                .or_insert_with(|| Arc::new(Semaphore::new(self.mass_query_permits))),
        )
    }
}

async fn fetch_and_verify_upstream_narinfo(
    http: &HttpClientForUserSuppliedUrls,
    upstream_query_limits: &UpstreamQueryLimits,
    ep: &UpstreamEndpoint,
    hash: &str,
    store_path: &str,
    taken_request_slot: Option<OwnedSemaphorePermit>,
) -> SharedProbeOutcome {
    let permit_wait = Instant::now();
    let slot = async {
        match taken_request_slot {
            Some(slot) => Ok(slot),
            None => {
                upstream_query_limits
                    .lookup_semaphore(ep)
                    .acquire_owned()
                    .await
            }
        }
    };
    let _permit = match tokio::time::timeout(PERMIT_ACQUIRE_TIMEOUT, slot).await {
        Ok(Ok(permit)) => permit,
        Ok(Err(_)) | Err(_) => {
            return SharedProbeOutcome {
                latency_ms: permit_wait.elapsed().as_secs_f64() * 1000.0,
                kind: SampleKind::Error,
                hit: None,
                request_sent: false,
            };
        }
    };
    let started = Instant::now();
    let response = request_narinfo(
        http,
        ep.id,
        &ep.url,
        ep.http1_only,
        None,
        hash,
        upstream_query_limits.narinfo_request_timeout,
    )
    .await;
    let latency_ms = started.elapsed().as_secs_f64() * 1000.0;

    let (kind, hit, failure_reason) = match response {
        Ok(r) => match (sample_kind_from_status(r.status()), r.status()) {
            (SampleKind::Hit, status) => match read_upstream_narinfo_body(r).await {
                Some(body) => match verified_narinfo(ep, hash, store_path, &body) {
                    Some(path) => (SampleKind::Hit, Some((path, body)), String::new()),
                    None => (SampleKind::Miss, None, String::new()),
                },
                None => (
                    SampleKind::Error,
                    None,
                    format!("HTTP {status}, unreadable narinfo"),
                ),
            },
            (SampleKind::Miss, _) => (SampleKind::Miss, None, String::new()),
            (SampleKind::Error, status) => (SampleKind::Error, None, format!("HTTP {status}")),
        },
        Err(reason) => (SampleKind::Error, None, reason),
    };
    record_request_outcome(ep.id, &ep.url, kind, started, &failure_reason);
    SharedProbeOutcome {
        latency_ms,
        kind,
        hit,
        request_sent: true,
    }
}

async fn probe_one(
    http: &HttpClientForUserSuppliedUrls,
    upstream_query_limits: &Arc<UpstreamQueryLimits>,
    ep: &UpstreamEndpoint,
    mapper: &StorePathMapper,
    hash: &str,
    store_path: &str,
    mut taken_request_slot: Option<OwnedSemaphorePermit>,
) -> (f64, SampleKind, Option<VerifiedPath>, bool) {
    enum StartOrWait {
        Start(watch::Sender<Option<SharedProbeOutcome>>),
        Wait(watch::Receiver<Option<SharedProbeOutcome>>),
    }

    let key = (ep.id, hash.to_owned());
    let (outcome, sent_request) = loop {
        let action = {
            let mut in_flight = upstream_query_limits.in_flight.lock();
            if let Some(existing) = in_flight.get(&key) {
                StartOrWait::Wait(existing.clone())
            } else {
                let (tx, rx) = watch::channel(None);
                in_flight.insert(key.clone(), rx);
                StartOrWait::Start(tx)
            }
        };

        match action {
            StartOrWait::Start(tx) => {
                let mut guard = InFlightSlotGuard {
                    limits: Arc::clone(upstream_query_limits),
                    key: Some(key.clone()),
                };
                let outcome = fetch_and_verify_upstream_narinfo(
                    http,
                    upstream_query_limits,
                    ep,
                    hash,
                    store_path,
                    taken_request_slot.take(),
                )
                .await;
                if let Some(k) = guard.key.take() {
                    upstream_query_limits.in_flight.lock().remove(&k);
                }
                let _ = tx.send(Some(outcome.clone()));
                let sent_request = outcome.request_sent;
                break (outcome, sent_request);
            }
            StartOrWait::Wait(mut rx) => {
                taken_request_slot = None;
                if let Ok(guard) = rx.wait_for(Option::is_some).await
                    && let Some(outcome) = guard.as_ref().cloned()
                {
                    break (outcome, false);
                }
            }
        }
    };
    match outcome.kind {
        SampleKind::Hit => match outcome.hit {
            Some((cp, narinfo)) if cp.path == store_path => match inbound_cached_path(mapper, cp) {
                Ok(path) => (
                    outcome.latency_ms,
                    SampleKind::Hit,
                    Some(VerifiedPath {
                        verified_by: ep.id,
                        path,
                        narinfo,
                    }),
                    sent_request,
                ),
                Err(_) => (outcome.latency_ms, SampleKind::Miss, None, sent_request),
            },
            _ => (outcome.latency_ms, SampleKind::Miss, None, sent_request),
        },
        SampleKind::Miss => (outcome.latency_ms, SampleKind::Miss, None, sent_request),
        SampleKind::Error => (outcome.latency_ms, SampleKind::Error, None, sent_request),
    }
}

#[derive(Debug, Clone)]
pub struct UpstreamProbe {
    pub id: CacheUpstreamId,
    pub url: ValidatedHttpBaseUrl,
    pub public_key: String,
    pub http1_only: bool,
    pub credential: Option<std::sync::Arc<HttpUpstreamCredential>>,
}

#[derive(Debug, Clone)]
pub struct UpstreamNarinfo {
    pub upstream: CacheUpstreamId,
    pub path_info: NixPathInfo,
}

pub enum FileLookup<T> {
    Found(T),
    NotFoundUpstream,
    Unavailable { retry_after: Duration },
}

impl<T> FileLookup<T> {
    pub fn found(self) -> Option<T> {
        match self {
            Self::Found(file) => Some(file),
            Self::NotFoundUpstream | Self::Unavailable { .. } => None,
        }
    }

    pub(crate) fn without_file(unanswered: &[CacheUpstreamId]) -> Self {
        let now = Instant::now();
        if unanswered
            .iter()
            .all(|id| breakers().is_offline_at(*id, now))
        {
            return Self::NotFoundUpstream;
        }
        Self::Unavailable {
            retry_after: retry_delay(unanswered),
        }
    }
}

fn retry_delay(unanswered: &[CacheUpstreamId]) -> Duration {
    let now = Instant::now();
    unanswered
        .iter()
        .filter_map(|id| breakers().cooldown_ends_at(*id))
        .map(|end| end.saturating_duration_since(now))
        .max()
        .unwrap_or(Duration::from_secs(5))
}

pub(crate) fn sample_kind_from_status(status: reqwest::StatusCode) -> SampleKind {
    use reqwest::StatusCode;
    match status {
        status if status.is_success() => SampleKind::Hit,
        StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::GONE => SampleKind::Miss,
        _ => SampleKind::Error,
    }
}

pub(crate) fn server_broken_from_status(status: reqwest::StatusCode) -> bool {
    use reqwest::StatusCode;
    !status.is_client_error()
        || matches!(
            status,
            StatusCode::UNAUTHORIZED | StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
        )
}

static MISS_CACHE_WRITES_PER_SECOND: LazyLock<DefaultDirectRateLimiter> = LazyLock::new(|| {
    RateLimiter::direct(
        Quota::per_second(NonZeroU32::new(50).unwrap_or(NonZeroU32::MIN))
            .allow_burst(NonZeroU32::new(5_000).unwrap_or(NonZeroU32::MIN)),
    )
});

pub async fn find_first_signed_upstream_narinfo<C: ConnectionTrait>(
    db: &C,
    http: &HttpClientForUserSuppliedUrls,
    upstream_caches: &[UpstreamProbe],
    path_hash: &str,
) -> FileLookup<UpstreamNarinfo> {
    use futures::stream::{FuturesUnordered, StreamExt as _};

    let ids: Vec<CacheUpstreamId> = upstream_caches.iter().map(|u| u.id).collect();
    let stored: HashMap<CacheUpstreamId, Option<String>> =
        load_narinfo_answers_best_effort(db, &ids, &[path_hash.to_owned()])
            .await
            .into_iter()
            .map(|answer| (answer.upstream, answer.narinfo))
            .collect();
    let verify = |u: &UpstreamProbe, body: &str| {
        parse_upstream_narinfo_for_requested_path_with_valid_signature(
            u.id,
            &u.public_key,
            path_hash,
            None,
            body,
        )
        .map(|path_info| UpstreamNarinfo {
            upstream: u.id,
            path_info,
        })
    };
    if let Some(found) = upstream_caches
        .iter()
        .find_map(|u| verify(u, stored.get(&u.id)?.as_deref()?))
    {
        return FileLookup::Found(found);
    }

    let (asked, mut unanswered): (Vec<_>, Vec<_>) = upstream_caches
        .iter()
        .filter(|u| !matches!(stored.get(&u.id), Some(None)))
        .partition(|u| breakers().allows(u.id));
    let mut futs: FuturesUnordered<_> = asked
        .into_iter()
        .map(|u| async move {
            let sent_at = Instant::now();
            let response = request_narinfo(
                http,
                u.id,
                &u.url,
                u.http1_only,
                u.credential.as_deref(),
                path_hash,
                PROBE_TIMEOUT,
            )
            .await;
            let (kind, failure_reason) = match &response {
                Ok(response) => (
                    sample_kind_from_status(response.status()),
                    format!("HTTP {}", response.status()),
                ),
                Err(reason) => (SampleKind::Error, reason.clone()),
            };
            record_request_outcome(u.id, &u.url, kind, sent_at, &failure_reason);
            let body = match (kind, response) {
                (SampleKind::Hit, Ok(response)) => {
                    read_upstream_narinfo_body(response).await.map(Some)
                }
                (SampleKind::Miss, _) => Some(None),
                (SampleKind::Hit | SampleKind::Error, _) => None,
            };
            (u, body)
        })
        .collect();

    let mut answers = Vec::new();
    let mut found = None;
    while let Some((u, answer)) = futs.next().await {
        let Some(body) = answer else {
            unanswered.push(u);
            continue;
        };
        found = body.as_deref().and_then(|body| verify(u, body));
        let is_stored = found.is_some()
            || (http.cache_forwarded_count() <= 1 && MISS_CACHE_WRITES_PER_SECOND.check().is_ok());
        if is_stored {
            answers.push(StoredNarinfoAnswer {
                upstream: u.id,
                store_hash: path_hash.to_owned(),
                narinfo: body.filter(|_| found.is_some()),
            });
        }
        if found.is_some() {
            break;
        }
    }
    drop(futs);
    save_narinfo_answers_best_effort(db, &answers).await;
    let unanswered: Vec<CacheUpstreamId> = unanswered.iter().map(|u| u.id).collect();
    found.map_or_else(|| FileLookup::without_file(&unanswered), FileLookup::Found)
}

async fn load_narinfo_answers_best_effort<C: ConnectionTrait>(
    db: &C,
    upstreams: &[CacheUpstreamId],
    store_hashes: &[String],
) -> Vec<StoredNarinfoAnswer> {
    fresh_upstream_narinfo_answers(db, upstreams, store_hashes, NARINFO_CACHE_LIFETIME)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "Can't read stored upstream narinfo answers. Asking the upstream caches instead.");
            Vec::new()
        })
}

async fn save_narinfo_answers_best_effort<C: ConnectionTrait>(
    db: &C,
    answers: &[StoredNarinfoAnswer],
) {
    if let Err(error) = store_upstream_narinfo_answers(db, answers).await {
        tracing::warn!(%error, "Can't save the upstream narinfo response. Later lookups query the upstream cache again.");
    }
}

pub fn inbound_cached_path(
    mapper: &StorePathMapper,
    cp: CachedPath,
) -> Result<CachedPath, StorePathError> {
    Ok(CachedPath {
        path: mapper.inbound_text_if_exact_store_path(&cp.path)?,
        references: cp
            .references
            .map(|refs| {
                refs.iter()
                    .map(|r| mapper.inbound_text_if_exact_store_path(r))
                    .collect()
            })
            .transpose()?,
        deriver: cp
            .deriver
            .map(|d| mapper.inbound_text_if_exact_store_path(&d))
            .transpose()?,
        ..cp
    })
}

pub async fn lookup_upstream_narinfo(
    http: &HttpClientForUserSuppliedUrls,
    endpoints: Arc<Vec<UpstreamEndpoint>>,
    upstream_query_limits: Arc<UpstreamQueryLimits>,
    mapper: StorePathMapper,
    target: StorePath,
) -> ProbeResult {
    use futures::stream::{FuturesUnordered, StreamExt as _};

    let original = mapper.outbound(&target);
    let hash = original.hash().to_string();
    let store_path = original.full();
    let mut samples = Vec::new();
    let mut missed_upstreams = Vec::new();
    let mut failed_upstreams = Vec::new();

    // A tripped upstream is skipped rather than probed and recorded. Folding a sample never taken
    // would poison the hit rate that the ordering is built on.
    let tripped: Vec<CacheUpstreamId> = endpoints
        .iter()
        .map(|e| e.id)
        .filter(|id| !breakers().allows(*id))
        .collect();
    let endpoints: Arc<Vec<UpstreamEndpoint>> = if tripped.is_empty() {
        endpoints
    } else {
        Arc::new(
            endpoints
                .iter()
                .filter(|e| !tripped.contains(&e.id))
                .cloned()
                .collect(),
        )
    };

    let ask_all_caches_first = endpoints.len() <= FIRST_ROUND_ALL_CACHES_LIMIT;
    let mut remaining_never_copy = endpoints.iter().filter(|e| e.never_copy_to_cache).count();
    let mut unasked_caches_by_rating = endpoints.as_slice();
    let mut pending_cache_requests = FuturesUnordered::new();
    let mut results = Vec::new();
    let mut have_hit = false;
    let mut have_never_copy_hit = false;
    loop {
        while !have_hit && let Some((ep, lower_rated)) = unasked_caches_by_rating.split_first() {
            let taken_request_slot = upstream_query_limits
                .lookup_semaphore(ep)
                .try_acquire_owned()
                .ok();
            let ask_in_parallel =
                ask_all_caches_first || (!results.is_empty() && taken_request_slot.is_some());
            if !ask_in_parallel && !pending_cache_requests.is_empty() {
                break;
            }
            unasked_caches_by_rating = lower_rated;
            let (limits, mapper, hash, path) =
                (&upstream_query_limits, &mapper, &hash, &store_path);
            pending_cache_requests.push(async move {
                let (latency, kind, hit, sent_request) =
                    probe_one(http, limits, ep, mapper, hash, path, taken_request_slot).await;
                (ep, latency, kind, hit, sent_request)
            });
        }
        let Some((ep, latency, kind, hit, sent_request)) = pending_cache_requests.next().await
        else {
            break;
        };
        if ep.never_copy_to_cache {
            remaining_never_copy = remaining_never_copy.saturating_sub(1);
        }
        if sent_request {
            samples.push(ProbeSample {
                upstream: ep.id,
                latency_ms: latency,
                kind,
            });
        }
        match kind {
            SampleKind::Miss => missed_upstreams.push(ep.id),
            SampleKind::Error => failed_upstreams.push(ep.id),
            SampleKind::Hit => {}
        }
        if hit.is_some() {
            have_hit = true;
            have_never_copy_hit |= ep.never_copy_to_cache;
        }
        results.push((ep, latency, hit));
        if have_never_copy_hit || (have_hit && remaining_never_copy == 0) {
            break;
        }
    }

    ProbeResult::settle(
        select_best_hit(results),
        samples,
        missed_upstreams,
        tripped,
        failed_upstreams,
    )
}

#[derive(Debug, Clone)]
pub struct VerifiedPath {
    pub verified_by: CacheUpstreamId,
    pub path: CachedPath,
    pub narinfo: String,
}

#[derive(Debug, Default)]
pub struct BatchProbe {
    pub found: HashMap<String, VerifiedPath>,
    pub unanswered: HashMap<String, Vec<CacheUpstreamId>>,
    pub missed: HashSet<String>,
    pub upstream_misses: HashMap<String, Vec<CacheUpstreamId>>,
    pub stats: HashMap<CacheUpstreamId, UpstreamAccum>,
}

async fn probe_window_with_flush<C: ConnectionTrait>(
    narinfo_save_target: Option<(&C, &HashMap<String, String>)>,
    http: &HttpClientForUserSuppliedUrls,
    mut endpoints: Vec<UpstreamEndpoint>,
    upstream_query_limits: Arc<UpstreamQueryLimits>,
    mapper: StorePathMapper,
    targets: Vec<StorePath>,
    batch: &mut BatchProbe,
) {
    use futures::stream::{FuturesUnordered, StreamExt as _};

    if targets.is_empty() || endpoints.is_empty() {
        return;
    }

    order_endpoints(&mut endpoints);
    let endpoints = Arc::new(endpoints);
    let mut futs = FuturesUnordered::new();
    let mut iter = targets.into_iter();
    let push = |futs: &mut FuturesUnordered<_>, target: StorePath| {
        let eps = Arc::clone(&endpoints);
        let limits = Arc::clone(&upstream_query_limits);
        let mapper = mapper.clone();
        futs.push(async move {
            let hash = target.hash().to_owned();
            let res = lookup_upstream_narinfo(http, eps, limits, mapper, target).await;
            (hash, res)
        });
    };
    for _ in 0..BATCH_WINDOW {
        match iter.next() {
            Some(target) => push(&mut futs, target),
            None => break,
        }
    }

    let mut pending_answers: Vec<StoredNarinfoAnswer> =
        Vec::with_capacity(NARINFO_FLUSH_BATCH_SIZE);
    while let Some((hash, res)) = futs.next().await {
        fold_samples(&res.samples, &mut batch.stats);
        let sent_hash = narinfo_save_target.and_then(|(_, hashes)| hashes.get(&hash));
        if let Some(sent_hash) = sent_hash {
            for sample in &res.samples {
                if sample.kind == SampleKind::Miss {
                    pending_answers.push(StoredNarinfoAnswer {
                        upstream: sample.upstream,
                        store_hash: sent_hash.clone(),
                        narinfo: None,
                    });
                }
            }
        }
        if !res.missed_upstreams.is_empty() {
            batch
                .upstream_misses
                .insert(hash.clone(), res.missed_upstreams);
        }
        match res.best {
            Some(found) => {
                if let Some(sent_hash) = sent_hash {
                    pending_answers.push(StoredNarinfoAnswer {
                        upstream: found.verified_by,
                        store_hash: sent_hash.clone(),
                        narinfo: Some(found.narinfo.clone()),
                    });
                }
                batch.found.insert(hash, found);
            }
            None if res.unanswered.is_empty() => {
                batch.missed.insert(hash);
            }
            None => {
                batch.unanswered.insert(hash, res.unanswered);
            }
        }

        if let Some((db, _)) = narinfo_save_target
            && pending_answers.len() >= NARINFO_FLUSH_BATCH_SIZE
        {
            let flush = std::mem::take(&mut pending_answers);
            save_narinfo_answers_best_effort(db, &flush).await;
        }
        if let Some(target) = iter.next() {
            push(&mut futs, target);
        }
    }
    if let Some((db, _)) = narinfo_save_target
        && !pending_answers.is_empty()
    {
        save_narinfo_answers_best_effort(db, &pending_answers).await;
    }
}

#[cfg(test)]
async fn probe_batch(
    http: &HttpClientForUserSuppliedUrls,
    endpoints: Vec<UpstreamEndpoint>,
    upstream_query_limits: Arc<UpstreamQueryLimits>,
    mapper: StorePathMapper,
    targets: Vec<StorePath>,
) -> BatchProbe {
    let mut batch = BatchProbe::default();
    probe_window_with_flush(
        None::<(&sea_orm::DatabaseConnection, &HashMap<String, String>)>,
        http,
        endpoints,
        upstream_query_limits,
        mapper,
        targets,
        &mut batch,
    )
    .await;
    batch
}

pub async fn probe_batch_cached<C: ConnectionTrait>(
    db: &C,
    http: &HttpClientForUserSuppliedUrls,
    mut endpoints: Vec<UpstreamEndpoint>,
    upstream_query_limits: Arc<UpstreamQueryLimits>,
    mapper: StorePathMapper,
    targets: Vec<StorePath>,
) -> BatchProbe {
    let mut batch = BatchProbe::default();
    if targets.is_empty() || endpoints.is_empty() {
        return batch;
    }

    order_endpoints(&mut endpoints);
    let ids: Vec<CacheUpstreamId> = endpoints.iter().map(|e| e.id).collect();
    let mut seen_hashes: HashSet<String> = HashSet::with_capacity(targets.len());
    let target_pairs: Vec<(StorePath, OriginalStorePath)> = targets
        .into_iter()
        .filter(|target| seen_hashes.insert(target.hash().to_owned()))
        .map(|target| {
            let original = mapper.outbound(&target);
            (target, original)
        })
        .collect();

    let sent_hashes: Vec<String> = target_pairs
        .iter()
        .map(|(_, original)| original.hash().to_string())
        .collect();
    let stored: HashMap<(CacheUpstreamId, String), Option<String>> =
        load_narinfo_answers_best_effort(db, &ids, &sent_hashes)
            .await
            .into_iter()
            .map(|answer| ((answer.upstream, answer.store_hash), answer.narinfo))
            .collect();

    let mut sent_hash_by_target_hash = HashMap::new();
    let mut uncached_store_paths = Vec::new();
    for (target, original) in target_pairs {
        let sent_hash = original.hash().to_string();
        if let Some(found) = first_verified_narinfo(&endpoints, &stored, &mapper, &original) {
            batch.found.insert(target.hash().to_owned(), found);
        } else if ids
            .iter()
            .all(|&id| matches!(stored.get(&(id, sent_hash.clone())), Some(None)))
        {
            batch.missed.insert(target.hash().to_owned());
        } else {
            sent_hash_by_target_hash.insert(target.hash().to_owned(), sent_hash);
            uncached_store_paths.push(target);
        }
    }
    probe_window_with_flush(
        Some((db, &sent_hash_by_target_hash)),
        http,
        endpoints,
        upstream_query_limits,
        mapper,
        uncached_store_paths,
        &mut batch,
    )
    .await;
    batch
}

fn first_verified_narinfo(
    endpoints: &[UpstreamEndpoint],
    stored: &HashMap<(CacheUpstreamId, String), Option<String>>,
    mapper: &StorePathMapper,
    original: &OriginalStorePath,
) -> Option<VerifiedPath> {
    let hash = original.hash().to_string();
    let store_path = original.full();
    for ep in endpoints {
        let Some(answer) = stored.get(&(ep.id, hash.clone())) else {
            if ep.never_copy_to_cache {
                return None;
            }
            continue;
        };
        let Some(body) = answer.as_deref() else {
            continue;
        };
        if let Some(unmapped) = verified_narinfo(ep, &hash, &store_path, body)
            && let Ok(path) = inbound_cached_path(mapper, unmapped)
        {
            return Some(VerifiedPath {
                verified_by: ep.id,
                path,
                narinfo: body.to_owned(),
            });
        }
    }
    None
}

pub fn verified_narinfo(
    ep: &UpstreamEndpoint,
    path_hash: &str,
    store_path: &str,
    body: &str,
) -> Option<CachedPath> {
    let Some(public_key) = ep.public_key.as_deref() else {
        tracing::warn!(upstream = %ep.id, "upstream has no public_key; ignoring its narinfo");
        return None;
    };
    let path_info = parse_upstream_narinfo_for_requested_path_with_valid_signature(
        ep.id,
        public_key,
        path_hash,
        Some(store_path),
        body,
    )?;
    Some(cached_path_from_upstream_narinfo(
        ep.url.as_str(),
        store_path,
        path_info,
    ))
}

fn parse_upstream_narinfo_for_requested_path_with_valid_signature(
    upstream: CacheUpstreamId,
    public_key: &str,
    path_hash: &str,
    requested_store_path: Option<&str>,
    body: &str,
) -> Option<NixPathInfo> {
    let path_info = match parse_narinfo_body(body) {
        Ok(path_info) => path_info,
        Err(error) => {
            tracing::warn!(
                upstream = %upstream,
                path_hash,
                %error,
                "discard invalid upstream narinfo"
            );
            return None;
        }
    };
    if !names_path_hash(&path_info, path_hash)
        || requested_store_path
            .is_some_and(|requested| !narinfo_matches_full_store_path(&path_info, requested))
        || !gradient_sources::verify_narinfo_signature(public_key, &path_info)
    {
        tracing::warn!(
            upstream = %upstream,
            path_hash,
            "upstream narinfo is not signed by its configured public_key for this path; dropping"
        );
        return None;
    }
    Some(path_info)
}

fn names_path_hash(path_info: &NixPathInfo, path_hash: &str) -> bool {
    StorePath::parse_stored(&path_info.store_path).is_ok_and(|p| p.hash() == path_hash)
}

fn narinfo_matches_full_store_path(path_info: &NixPathInfo, requested_store_path: &str) -> bool {
    match (
        StorePath::parse_stored(&path_info.store_path),
        StorePath::parse_stored(requested_store_path),
    ) {
        (Ok(named), Ok(requested)) => named == requested,
        _ => false,
    }
}

fn store_path_with_nix_store_prefix(name_or_path: &str) -> String {
    if name_or_path.starts_with("/nix/store/") {
        name_or_path.to_owned()
    } else {
        format!("/nix/store/{name_or_path}")
    }
}

pub fn cached_path_from_upstream_narinfo(
    base_url: &str,
    store_path: &str,
    path_info: NixPathInfo,
) -> CachedPath {
    CachedPath {
        path: store_path.to_string(),
        cached: true,
        file_size: path_info.file_size,
        nar_size: Some(path_info.nar_size),
        url: Some(format!("{}/{}", base_url.trim_end_matches('/'), path_info.url).into()),
        nar_hash: Some(path_info.nar_hash),
        file_hash: path_info.file_hash,
        references: Some(
            path_info
                .references
                .iter()
                .map(|r| store_path_with_nix_store_prefix(r))
                .collect(),
        ),
        signatures: Some(path_info.signature_lines),
        deriver: path_info
            .deriver
            .filter(|d| !d.is_empty())
            .map(|d| store_path_with_nix_store_prefix(&d)),
        ca: path_info.ca.filter(|c| !c.is_empty()),
    }
}

#[cfg(test)]
pub(crate) fn http_client_for_user_supplied_urls_allowing_loopback() -> HttpClientForUserSuppliedUrls
{
    let allowlist = gradient_util::http_validation::UserUrlDestinationAllowlist::parse(&[
        "127.0.0.0/8".to_owned(),
        "::1/128".to_owned(),
    ])
    .unwrap();
    HttpClientForUserSuppliedUrls::new(allowlist).unwrap()
}

#[cfg(test)]
mod tests {
    use super::{
        BREAKER_COOLDOWN, FileLookup, OFFLINE_AFTER, SampleKind, TRIP_AFTER, UpstreamBreakers,
        breakers,
    };
    use gradient_types::ids::CacheUpstreamId;
    use std::time::{Duration, Instant};

    fn upstream(n: u128) -> CacheUpstreamId {
        CacheUpstreamId::new(uuid::Uuid::from_u128(n))
    }

    #[test]
    fn a_black_holed_upstream_is_taken_out_of_rotation() {
        let b = UpstreamBreakers::new();
        let id = upstream(1);
        let t0 = Instant::now();

        for _ in 0..TRIP_AFTER {
            assert!(b.allows_at(id, t0), "must keep trying up to the threshold");
            b.record_at(id, SampleKind::Error, t0, t0);
        }

        assert!(!b.allows_at(id, t0), "the upstream should be tripped");
    }

    #[test]
    fn a_miss_is_not_a_failure() {
        let b = UpstreamBreakers::new();
        let id = upstream(2);
        let t0 = Instant::now();

        for _ in 0..(TRIP_AFTER * 3) {
            b.record_at(id, SampleKind::Miss, t0, t0);
        }

        assert!(b.allows_at(id, t0));
    }

    #[test]
    fn a_success_resets_the_failure_count() {
        let b = UpstreamBreakers::new();
        let id = upstream(3);
        let t0 = Instant::now();

        b.record_at(id, SampleKind::Error, t0, t0);
        b.record_at(id, SampleKind::Error, t0, t0);
        b.record_at(id, SampleKind::Hit, t0, t0);
        b.record_at(id, SampleKind::Error, t0, t0);

        assert!(b.allows_at(id, t0), "two strikes short of the threshold");
    }

    #[test]
    fn slow_requests_sent_before_the_last_answer_do_not_trip_the_upstream() {
        let b = UpstreamBreakers::new();
        let id = upstream(6);
        let sent = Instant::now();
        let answered = sent + Duration::from_millis(150);
        let timed_out = sent + Duration::from_secs(2);

        b.record_at(id, SampleKind::Miss, answered, answered);
        for _ in 0..TRIP_AFTER {
            b.record_at(id, SampleKind::Error, sent, timed_out);
        }
        assert!(
            b.allows_at(id, timed_out),
            "the upstream answered meanwhile"
        );

        for _ in 0..TRIP_AFTER {
            b.record_at(id, SampleKind::Error, timed_out, timed_out);
        }
        assert!(
            !b.allows_at(id, timed_out),
            "requests sent after the last answer still trip"
        );
    }

    #[test]
    fn a_tripped_upstream_is_retried_after_the_cooldown() {
        let b = UpstreamBreakers::new();
        let id = upstream(4);
        let t0 = Instant::now();

        for _ in 0..TRIP_AFTER {
            b.record_at(id, SampleKind::Error, t0, t0);
        }
        assert!(!b.allows_at(id, t0));

        let later = t0 + BREAKER_COOLDOWN + Duration::from_secs(1);
        assert!(
            b.allows_at(id, later),
            "cooldown must let one probe through"
        );
    }

    #[test]
    fn a_still_broken_upstream_trips_again_on_the_next_failure() {
        let b = UpstreamBreakers::new();
        let id = upstream(5);
        let t0 = Instant::now();

        for _ in 0..TRIP_AFTER {
            b.record_at(id, SampleKind::Error, t0, t0);
        }
        let later = t0 + BREAKER_COOLDOWN + Duration::from_secs(1);
        assert!(b.allows_at(id, later));

        b.record_at(id, SampleKind::Error, later, later);
        assert!(
            !b.allows_at(id, later),
            "one failure re-trips a half-open upstream"
        );
    }

    #[test]
    fn an_upstream_is_offline_after_minutes_of_failures_until_the_first_answer() {
        let b = UpstreamBreakers::new();
        let id = upstream(7);
        let t0 = Instant::now();
        let later = t0 + OFFLINE_AFTER;

        b.record_at(id, SampleKind::Error, t0, t0);
        assert!(!b.is_offline_at(id, later), "a single failure is no outage");
        let outage_starts = (1..TRIP_AFTER)
            .filter(|_| b.record_at(id, SampleKind::Error, t0, t0))
            .count();
        assert_eq!(outage_starts, 1);
        assert!(!b.is_offline_at(id, later - Duration::from_secs(1)));

        assert!(!b.record_at(id, SampleKind::Error, later, later));
        assert!(b.is_offline_at(id, later), "a new failure keeps the start");
        assert!(
            b.allows_at(id, later + BREAKER_COOLDOWN),
            "an offline upstream is still asked after each pause"
        );

        b.record_at(id, SampleKind::Miss, later, later);
        assert!(!b.is_offline_at(id, later));
    }

    #[test]
    fn a_path_is_missing_only_while_every_unanswered_upstream_is_offline() {
        let (offline, failing) = (CacheUpstreamId::now_v7(), CacheUpstreamId::now_v7());
        let now = Instant::now();
        let Some(earlier) = now.checked_sub(OFFLINE_AFTER) else {
            return;
        };
        for _ in 0..TRIP_AFTER {
            breakers().record_at(offline, SampleKind::Error, earlier, earlier);
            breakers().record_at(failing, SampleKind::Error, now, now);
        }

        assert!(matches!(
            FileLookup::<()>::without_file(&[offline]),
            FileLookup::NotFoundUpstream
        ));
        assert!(matches!(
            FileLookup::<()>::without_file(&[offline, failing]),
            FileLookup::Unavailable { .. }
        ));
    }

    async fn black_hole() -> (super::ValidatedHttpBaseUrl, tokio::net::TcpListener) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        (format!("http://{addr}").parse().unwrap(), listener)
    }

    #[tokio::test]
    async fn a_black_hole_is_bounded_by_the_probe_timeout() {
        let (url, _listener) = black_hole().await;
        let probes = vec![super::UpstreamProbe {
            id: upstream(10),
            url,
            public_key: "test:0000000000000000000000000000000000000000000=".into(),
            credential: None,
            http1_only: false,
        }];

        let started = Instant::now();
        let got = super::find_first_signed_upstream_narinfo(
            &sea_orm::DatabaseConnection::default(),
            &crate::upstream::http_client_for_user_supplied_urls_allowing_loopback(),
            &probes,
            "brj5bb4pny8pnngq3qdymkllwql6z29j",
        )
        .await;
        let elapsed = started.elapsed();

        assert!(got.found().is_none());
        assert!(
            elapsed < Duration::from_secs(super::PROBE_TIMEOUT_SECS + 3),
            "a dead upstream must not hold the request: took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn a_tripped_upstream_is_not_probed_at_all() {
        let (url, _listener) = black_hole().await;
        let id = upstream(11);
        for _ in 0..TRIP_AFTER {
            breakers().record(id, SampleKind::Error, Instant::now());
        }
        let probes = vec![super::UpstreamProbe {
            id,
            url,
            public_key: "test:0000000000000000000000000000000000000000000=".into(),
            credential: None,
            http1_only: false,
        }];

        let started = Instant::now();
        let got = super::find_first_signed_upstream_narinfo(
            &sea_orm::DatabaseConnection::default(),
            &crate::upstream::http_client_for_user_supplied_urls_allowing_loopback(),
            &probes,
            "brj5bb4pny8pnngq3qdymkllwql6z29j",
        )
        .await;
        let elapsed = started.elapsed();

        assert!(got.found().is_none());
        assert!(
            elapsed < Duration::from_millis(500),
            "a tripped upstream must be skipped, not probed: took {elapsed:?}"
        );
    }

    use super::*;

    async fn upstream_answering(status: u16) -> (wiremock::MockServer, UpstreamEndpoint) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let endpoint = UpstreamEndpoint {
            url: server.uri().parse().unwrap(),
            ..ep(None, None)
        };
        (server, endpoint)
    }

    async fn lookup(endpoints: Vec<UpstreamEndpoint>) -> ProbeResult {
        lookup_upstream_narinfo(
            &crate::upstream::http_client_for_user_supplied_urls_allowing_loopback(),
            Arc::new(endpoints),
            Arc::new(UpstreamQueryLimits::new(4, 4)),
            gradient_types::StorePathMapper::for_cache(
                Arc::new(gradient_types::IdentityMapping),
                gradient_types::ids::CacheId::nil(),
            ),
            StorePath::parse_stored(SIGNED_PATH).expect("path"),
        )
        .await
    }

    #[tokio::test]
    async fn an_upstream_failing_to_answer_leaves_the_path_unanswered() {
        let (_missing, missing) = upstream_answering(404).await;
        let (_failing, failing) = upstream_answering(503).await;
        let failing_id = failing.id;

        let result = lookup(vec![missing, failing]).await;

        assert!(result.best.is_none());
        assert_eq!(result.unanswered, vec![failing_id]);
    }

    #[tokio::test]
    async fn a_miss_on_every_upstream_is_an_answer() {
        let (_a, a) = upstream_answering(403).await;
        let (_b, b) = upstream_answering(404).await;
        let (_c, c) = upstream_answering(410).await;

        let result = lookup(vec![a, b, c]).await;

        assert!(result.best.is_none());
        assert!(result.unanswered.is_empty(), "{:?}", result.unanswered);
    }

    #[tokio::test]
    async fn a_tripped_upstream_leaves_the_path_unanswered() {
        let (url, _listener) = black_hole().await;
        let tripped = UpstreamEndpoint {
            url,
            ..ep(None, None)
        };
        for _ in 0..TRIP_AFTER {
            breakers().record(tripped.id, SampleKind::Error, Instant::now());
        }
        let tripped_id = tripped.id;

        let result = lookup(vec![tripped]).await;

        assert!(result.best.is_none());
        assert_eq!(result.unanswered, vec![tripped_id]);
    }

    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    impl CapturedLogs {
        fn warning_lines(&self) -> Vec<String> {
            String::from_utf8(self.0.lock().unwrap().clone())
                .unwrap()
                .lines()
                .filter(|line| line.contains(" WARN "))
                .map(str::to_owned)
                .collect()
        }
    }

    #[tokio::test]
    async fn two_refused_upstream_cache_lookups_log_one_warning_until_refusal_reason_changes() {
        let logs = CapturedLogs::default();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .finish(),
        );
        let refused = UpstreamEndpoint {
            url: "http://10.0.0.1/private-path/".parse().unwrap(),
            ..ep(None, None)
        };

        lookup(vec![refused.clone()]).await;
        lookup(vec![refused.clone()]).await;

        let warnings = logs.warning_lines();
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(
            warnings[0].contains("host=10.0.0.1")
                && warnings[0].contains("The URL or a redirect")
                && warnings[0].contains("outbound.allowed_non_public_network_targets")
                && warnings[0].contains("outbound.allowedNonPublicNetworkTargets")
                && !warnings[0].contains("private-path"),
            "{}",
            warnings[0]
        );

        lookup(vec![UpstreamEndpoint {
            url: "http://10.0.0.2/".parse().unwrap(),
            ..refused
        }])
        .await;

        assert_eq!(logs.warning_lines().len(), 2, "{:#?}", logs.warning_lines());
    }

    #[tokio::test]
    async fn repeated_error_statuses_log_one_warning_with_the_status() {
        let logs = CapturedLogs::default();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .finish(),
        );
        let (_server, failing) = upstream_answering(503).await;

        for _ in 0..TRIP_AFTER + 1 {
            lookup(vec![failing.clone()]).await;
        }

        let warnings = logs.warning_lines();
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(
            warnings[0].contains("host=127.0.0.1")
                && warnings[0].contains("HTTP 503 Service Unavailable"),
            "{}",
            warnings[0]
        );
    }

    #[tokio::test]
    async fn upstream_cache_with_unresolvable_host_name_logs_one_warning_that_host_name_does_not_resolve()
     {
        let logs = CapturedLogs::default();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .finish(),
        );

        lookup(vec![UpstreamEndpoint {
            url: "http://upstream-name-that-does-not-resolve.invalid/"
                .parse()
                .unwrap(),
            ..ep(None, None)
        }])
        .await;

        let warnings = logs.warning_lines();
        assert_eq!(warnings.len(), 1, "{warnings:#?}");
        assert!(
            warnings[0].contains("The host name does not resolve"),
            "{}",
            warnings[0]
        );
    }

    #[test]
    fn upstream_narinfo_with_all_fields_converts_to_cached_path_keeping_every_field() {
        let body = "StorePath: /nix/store/6ak2iyrql4xlj0mpxcibqnzdlwl0vlwj-bzip2-0.6.1\n\
                    URL: nar/abc.nar.xz\n\
                    Compression: xz\n\
                    FileHash: sha256:124l7vc762nsgl8wmfgp1gm9vsl3gk0j6136nyv3ff7s7da11yvz\n\
                    FileSize: 35372\n\
                    NarHash: sha256:1bnnhb0pfx49mg15fmk3jx34wj8j24ygqcq7xww9g8qcyaf23rkf\n\
                    NarSize: 102760\n\
                    References: REFERENCES\n\
                    Deriver: vmc3d9j1qnwhqyxqkwzsnf3pv98shq18-bzip2-0.6.1.drv\n\
                    Sig: cache.nixos.org-1:a84Gyv6ieXj7HclpmXu/i+so=\n"
            .replace(
                "REFERENCES",
                &format!("{SIGNED_HASH}-dep1 /nix/store/{DIFFERENT_STORE_PATH_HASH}-dep2"),
            );
        let cp = cached_path_from_upstream_narinfo(
            "https://upstream.example/",
            "/nix/store/6ak2iyrql4xlj0mpxcibqnzdlwl0vlwj-bzip2-0.6.1",
            parse_narinfo_body(&body).expect("a valid narinfo"),
        );
        assert!(cp.cached);
        assert_eq!(
            cp.url.as_ref().map(
                gradient_wire::types::UrlWithSecretQuery::as_full_url_with_access_credential_query
            ),
            Some("https://upstream.example/nar/abc.nar.xz")
        );
        assert_eq!(cp.nar_size, Some(102760));
        assert_eq!(cp.file_size, Some(35372));
        assert_eq!(
            cp.nar_hash.as_deref(),
            Some("sha256:1bnnhb0pfx49mg15fmk3jx34wj8j24ygqcq7xww9g8qcyaf23rkf")
        );
        assert_eq!(
            cp.file_hash.as_deref(),
            Some("sha256:124l7vc762nsgl8wmfgp1gm9vsl3gk0j6136nyv3ff7s7da11yvz")
        );
        let refs = cp.references.unwrap();
        assert_eq!(refs.len(), 2);
        assert!(refs.contains(&format!("/nix/store/{SIGNED_HASH}-dep1")));
        assert!(refs.contains(&format!("/nix/store/{DIFFERENT_STORE_PATH_HASH}-dep2")));
        assert_eq!(
            cp.deriver.as_deref(),
            Some("/nix/store/vmc3d9j1qnwhqyxqkwzsnf3pv98shq18-bzip2-0.6.1.drv")
        );
        assert_eq!(cp.signatures.as_ref().unwrap().len(), 1);
    }

    fn narinfo_with_required_fields_and_one_signature() -> NixPathInfo {
        parse_narinfo_body(
            "StorePath: /nix/store/aa-x\nURL: nar/x.nar.xz\nCompression: xz\n\
             FileHash: sha256:deadbeef\nFileSize: 1\nNarHash: sha256:deadbeef\nNarSize: 1\n\
             Sig: up-1:AAAA\n",
        )
        .expect("a valid narinfo")
    }

    #[test]
    fn upstream_narinfo_to_cached_path_keeps_content_address() {
        let path_info = NixPathInfo {
            ca: Some("fixed:sha256:0abc".to_owned()),
            ..narinfo_with_required_fields_and_one_signature()
        };
        let cp = cached_path_from_upstream_narinfo("https://up/", "/nix/store/aa-x", path_info);
        assert_eq!(cp.ca.as_deref(), Some("fixed:sha256:0abc"));
    }

    #[test]
    fn test_upstream_narinfo_without_references_converts_to_cached_path_with_empty_references() {
        let cp = cached_path_from_upstream_narinfo(
            "https://up/",
            "/nix/store/aa-x",
            narinfo_with_required_fields_and_one_signature(),
        );
        assert_eq!(cp.references.as_deref(), Some(&[][..]));
    }

    #[test]
    fn upstream_narinfo_with_empty_deriver_converts_to_cached_path_without_deriver() {
        let path_info = NixPathInfo {
            deriver: Some(String::new()),
            ..narinfo_with_required_fields_and_one_signature()
        };
        let cp = cached_path_from_upstream_narinfo("https://up/", "/nix/store/aa-x", path_info);
        assert!(cp.deriver.is_none());
    }

    #[test]
    fn upstream_narinfo_to_cached_path_removes_trailing_slash_from_base_url_before_joining_nar_url()
    {
        let cp = cached_path_from_upstream_narinfo(
            "https://up.example/",
            "/nix/store/aa-x",
            narinfo_with_required_fields_and_one_signature(),
        );
        assert_eq!(
            cp.url.as_ref().map(
                gradient_wire::types::UrlWithSecretQuery::as_full_url_with_access_credential_query
            ),
            Some("https://up.example/nar/x.nar.xz")
        );
    }

    const SIGNED_HASH: &str = "brj5bb4pny8pnngq3qdymkllwql6z29j";
    const SIGNED_PATH: &str = "/nix/store/brj5bb4pny8pnngq3qdymkllwql6z29j-hello-2.12";

    fn signed_narinfo(store_path: &str) -> (String, String) {
        signed_narinfo_referencing(store_path, None)
    }

    fn signed_narinfo_referencing(store_path: &str, reference: Option<&str>) -> (String, String) {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let keypair = ed25519_compact::KeyPair::generate();
        let nar_hash = "sha256:1bnnhb0pfx49mg15fmk3jx34wj8j24ygqcq7xww9g8qcyaf23rkf";
        let full_reference = reference.map_or(String::new(), |r| format!("/nix/store/{r}"));
        let fingerprint = format!("1;{store_path};{nar_hash};120;{full_reference}");
        let sig = STANDARD.encode(*keypair.sk.sign(fingerprint, None));
        let body = format!(
            "StorePath: {store_path}\nURL: nar/x.nar.xz\nCompression: xz\nFileHash: {nar_hash}\n\
             FileSize: 100\nNarHash: {nar_hash}\nNarSize: 120\nReferences: {}\n\
             Sig: upstream-1:{sig}\n",
            reference.unwrap_or_default()
        );
        (body, format!("upstream-1:{}", STANDARD.encode(*keypair.pk)))
    }

    #[tokio::test]
    async fn an_upstream_is_asked_for_the_original_hash_and_answers_in_stored_form() {
        use gradient_entity::{EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH, RotatedHashMapping};
        let (original, stored) = (EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH);
        let (body, key) = signed_narinfo_referencing(
            &format!("/nix/store/{original}-hello"),
            Some(&format!("{original}-dep")),
        );
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!("/{original}.narinfo")))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;
        let endpoint = UpstreamEndpoint {
            url: server.uri().parse().unwrap(),
            public_key: Some(key),
            ..ep(None, None)
        };
        let mapper = gradient_types::StorePathMapper::for_cache(
            Arc::new(RotatedHashMapping),
            gradient_types::ids::CacheId::nil(),
        );

        let batch = probe_batch(
            &crate::upstream::http_client_for_user_supplied_urls_allowing_loopback(),
            vec![endpoint],
            Arc::new(UpstreamQueryLimits::new(4, 4)),
            mapper,
            vec![gradient_types::StorePath::from_hash_and_name_without_validation(stored, "hello")],
        )
        .await;

        let found = &batch.found[stored].path;
        assert_eq!(found.path, format!("/nix/store/{stored}-hello"));
        assert_eq!(
            found.references,
            Some(vec![format!("/nix/store/{stored}-dep")])
        );
    }

    #[test]
    fn inbound_cached_path_rejects_store_path_with_subpath_or_parent_traversal() {
        let original = gradient_entity::EXAMPLE_ORIGINAL_HASH;
        let mapper = gradient_types::StorePathMapper::for_cache(
            Arc::new(gradient_entity::RotatedHashMapping),
            gradient_types::ids::CacheId::nil(),
        );
        for path in [
            format!("/nix/store/{original}-hello/sub"),
            format!("/nix/store/{original}-hello/../x"),
        ] {
            let cached = CachedPath {
                path: path.clone(),
                ..Default::default()
            };
            assert!(inbound_cached_path(&mapper, cached).is_err(), "{path}");
        }
    }

    fn ep_with_key(public_key: Option<String>) -> UpstreamEndpoint {
        UpstreamEndpoint {
            public_key,
            ..ep(None, None)
        }
    }

    #[test]
    fn a_narinfo_signed_by_the_upstream_key_is_a_hit() {
        let (body, key) = signed_narinfo(SIGNED_PATH);
        let cp = verified_narinfo(&ep_with_key(Some(key)), SIGNED_HASH, SIGNED_PATH, &body)
            .expect("verified");
        assert_eq!(
            cp.url.as_ref().map(
                gradient_wire::types::UrlWithSecretQuery::as_full_url_with_access_credential_query
            ),
            Some("https://up.example/nar/x.nar.xz")
        );
    }

    #[test]
    fn an_unsigned_narinfo_is_a_miss() {
        let (body, key) = signed_narinfo(SIGNED_PATH);
        let unsigned: String = body
            .lines()
            .filter(|l| !l.starts_with("Sig: "))
            .map(|l| format!("{l}\n"))
            .collect();
        assert!(
            verified_narinfo(&ep_with_key(Some(key)), SIGNED_HASH, SIGNED_PATH, &unsigned)
                .is_none()
        );
    }

    #[test]
    fn a_narinfo_signed_by_another_key_is_a_miss() {
        let (body, _) = signed_narinfo(SIGNED_PATH);
        let (_, other_key) = signed_narinfo(SIGNED_PATH);
        assert!(
            verified_narinfo(
                &ep_with_key(Some(other_key)),
                SIGNED_HASH,
                SIGNED_PATH,
                &body
            )
            .is_none()
        );
    }

    #[test]
    fn a_signed_narinfo_for_another_path_is_a_miss() {
        let other = "/nix/store/0c7kxbq0fdq6pnxpzhg5yvbbrylx4v3f-evil-1.0";
        let (body, key) = signed_narinfo(other);
        assert!(
            verified_narinfo(&ep_with_key(Some(key)), SIGNED_HASH, SIGNED_PATH, &body).is_none()
        );
    }

    #[test]
    fn rejects_narinfo_signed_for_same_hash_but_different_store_name() {
        let (body, key) = signed_narinfo(&format!("/nix/store/{SIGNED_HASH}-other"));
        let requested = format!("/nix/store/{SIGNED_HASH}-name");
        assert!(
            verified_narinfo(&ep_with_key(Some(key)), SIGNED_HASH, &requested, &body).is_none()
        );
    }

    #[test]
    fn an_upstream_without_a_key_serves_nothing() {
        let (body, _) = signed_narinfo(SIGNED_PATH);
        assert!(verified_narinfo(&ep_with_key(None), SIGNED_HASH, SIGNED_PATH, &body).is_none());
    }

    const DIFFERENT_STORE_PATH_HASH: &str = "0c8xfp8wr4dhz8gm2qv5nk5r6dl7hzsk";

    fn unsigned_evil_store_path() -> String {
        format!("/nix/store/{DIFFERENT_STORE_PATH_HASH}-evil-1.0")
    }

    fn narinfo_texts_with_two_store_paths_and_upstream_public_key() -> (Vec<String>, String) {
        let (body, key) = signed_narinfo(SIGNED_PATH);
        let signed_line = format!("StorePath: {SIGNED_PATH}\n");
        let other_line = format!("StorePath: {}\n", unsigned_evil_store_path());
        let other_first = format!("{other_line}{body}");
        let other_second = body.replacen(&signed_line, &format!("{signed_line}{other_line}"), 1);
        let other_without_space = format!("StorePath:{}\n{body}", unsigned_evil_store_path());
        (vec![other_first, other_second, other_without_space], key)
    }

    #[test]
    fn rejects_signed_upstream_narinfo_with_two_store_path_lines_for_both_paths() {
        let (bodies, key) = narinfo_texts_with_two_store_paths_and_upstream_public_key();
        let endpoint = ep_with_key(Some(key));
        let mut accepted = Vec::new();
        for (body_index, body) in bodies.iter().enumerate() {
            for (hash, path) in [
                (SIGNED_HASH, SIGNED_PATH.to_owned()),
                (DIFFERENT_STORE_PATH_HASH, unsigned_evil_store_path()),
            ] {
                if verified_narinfo(&endpoint, hash, &path, body).is_some() {
                    accepted.push((body_index, path));
                }
            }
        }
        assert_eq!(accepted, Vec::new());
    }

    #[tokio::test]
    async fn upstream_narinfo_fetch_with_two_store_path_lines_returns_none_for_each_path_hash() {
        let (bodies, key) = narinfo_texts_with_two_store_paths_and_upstream_public_key();
        for body in bodies {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(body.clone()))
                .mount(&server)
                .await;
            let probes = vec![UpstreamProbe {
                id: CacheUpstreamId::now_v7(),
                url: server.uri().parse().unwrap(),
                public_key: key.clone(),
                credential: None,
                http1_only: false,
            }];
            for hash in [SIGNED_HASH, DIFFERENT_STORE_PATH_HASH] {
                let found = find_first_signed_upstream_narinfo(
                    &sea_orm::DatabaseConnection::default(),
                    &crate::upstream::http_client_for_user_supplied_urls_allowing_loopback(),
                    &probes,
                    hash,
                )
                .await;
                assert!(found.found().is_none(), "served for {hash}:\n{body}");
            }
        }
    }

    async fn start_mock_upstream_serving_signed_narinfo_and_fetch_narinfo(
        path_hash: &str,
    ) -> (CacheUpstreamId, Option<UpstreamNarinfo>) {
        let (body, key) = signed_narinfo(SIGNED_PATH);
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;
        let id = CacheUpstreamId::now_v7();
        let probes = vec![UpstreamProbe {
            id,
            url: server.uri().parse().unwrap(),
            public_key: key,
            credential: None,
            http1_only: false,
        }];
        let found = find_first_signed_upstream_narinfo(
            &sea_orm::DatabaseConnection::default(),
            &crate::upstream::http_client_for_user_supplied_urls_allowing_loopback(),
            &probes,
            path_hash,
        )
        .await;
        (id, found.found())
    }

    #[tokio::test]
    async fn fetch_returns_none_when_upstream_narinfo_is_signed_for_another_store_path() {
        let (_, found) =
            start_mock_upstream_serving_signed_narinfo_and_fetch_narinfo(DIFFERENT_STORE_PATH_HASH)
                .await;
        assert!(found.is_none());
    }

    #[tokio::test]
    async fn test_fetch_returns_verified_narinfo_with_upstream_id_when_upstream_cache_serves_correctly_signed_narinfo_for_requested_hash()
     {
        let (id, found) =
            start_mock_upstream_serving_signed_narinfo_and_fetch_narinfo(SIGNED_HASH).await;
        let found = found.expect("verified");
        assert_eq!(found.upstream, id);
        assert_eq!(found.path_info.store_path, SIGNED_PATH);
        assert_eq!(found.path_info.nar_size, 120);
    }

    fn identity_store_path_mapper() -> StorePathMapper {
        StorePathMapper::for_cache(
            Arc::new(gradient_types::IdentityMapping),
            gradient_types::ids::CacheId::nil(),
        )
    }

    async fn create_test_db_with_upstream_caches(
        upstreams: &[(CacheUpstreamId, bool)],
    ) -> gradient_fixtures::database::TestDatabase {
        use gradient_fixtures::rows;
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let connection = db.connection();
        gradient_db::rows::insert::<gradient_entity::user::Entity, _>(&connection, rows::user())
            .await
            .expect("insert user");
        gradient_db::rows::insert::<gradient_entity::cache::Entity, _>(&connection, rows::cache())
            .await
            .expect("insert cache");
        for &(id, never_copy_to_cache) in upstreams {
            gradient_db::rows::insert::<gradient_entity::cache_upstream::Entity, _>(
                &connection,
                gradient_entity::cache_upstream::Model {
                    never_copy_to_cache,
                    ..rows::external_upstream(
                        id,
                        rows::cache().id,
                        "https://up.example",
                        "up.example-1:key",
                    )
                },
            )
            .await
            .expect("insert upstream cache");
        }
        db
    }

    async fn mock_upstream_with_response(
        response: wiremock::ResponseTemplate,
        expected_requests: u64,
    ) -> (wiremock::MockServer, UpstreamEndpoint) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(response)
            .expect(expected_requests)
            .mount(&server)
            .await;
        let endpoint = UpstreamEndpoint {
            url: server.uri().parse().unwrap(),
            ..ep(None, None)
        };
        (server, endpoint)
    }

    async fn probe_batch_cached_for_path(
        db: &gradient_fixtures::database::TestDatabase,
        endpoints: Vec<UpstreamEndpoint>,
    ) -> BatchProbe {
        probe_batch_cached(
            &db.connection(),
            &crate::upstream::http_client_for_user_supplied_urls_allowing_loopback(),
            endpoints,
            Arc::new(UpstreamQueryLimits::new(4, 4)),
            identity_store_path_mapper(),
            vec![StorePath::parse_stored(SIGNED_PATH).expect("path")],
        )
        .await
    }

    async fn backdate_narinfo_answers(db: &gradient_fixtures::database::TestDatabase) {
        use gradient_entity::upstream_narinfo::{Column, Entity};
        use sea_orm::EntityTrait as _;
        Entity::update_many()
            .col_expr(
                Column::CheckedAt,
                sea_orm::sea_query::Expr::value(gradient_types::now() - chrono::Duration::hours(2)),
            )
            .exec(&db.connection())
            .await
            .expect("backdate answers");
    }

    fn signed_narinfo_response() -> (wiremock::ResponseTemplate, String) {
        let (body, key) = signed_narinfo(SIGNED_PATH);
        (
            wiremock::ResponseTemplate::new(200).set_body_string(body),
            key,
        )
    }

    #[tokio::test]
    async fn a_second_lookup_within_the_lifetime_sends_no_request() {
        let (response, key) = signed_narinfo_response();
        let (server, endpoint) = mock_upstream_with_response(response, 1).await;
        let endpoint = UpstreamEndpoint {
            public_key: Some(key),
            ..endpoint
        };
        let db = create_test_db_with_upstream_caches(&[(endpoint.id, false)]).await;

        for _ in 0..2 {
            let batch = probe_batch_cached_for_path(&db, vec![endpoint.clone()]).await;
            assert_eq!(batch.found[SIGNED_HASH].verified_by, endpoint.id);
        }

        server.verify().await;
        db.finish().await;
    }

    #[tokio::test]
    async fn a_stored_miss_is_reused_and_an_old_one_is_asked_again() {
        let (server, endpoint) =
            mock_upstream_with_response(wiremock::ResponseTemplate::new(404), 2).await;
        let db = create_test_db_with_upstream_caches(&[(endpoint.id, false)]).await;

        for _ in 0..2 {
            let batch = probe_batch_cached_for_path(&db, vec![endpoint.clone()]).await;
            assert!(batch.missed.contains(SIGNED_HASH));
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        backdate_narinfo_answers(&db).await;
        let batch = probe_batch_cached_for_path(&db, vec![endpoint.clone()]).await;
        assert!(batch.missed.contains(SIGNED_HASH));

        server.verify().await;
        db.finish().await;
    }

    #[tokio::test]
    async fn unanswered_targets_are_not_stored() {
        let (_server, endpoint) =
            mock_upstream_with_response(wiremock::ResponseTemplate::new(500), 1).await;
        let db = create_test_db_with_upstream_caches(&[(endpoint.id, false)]).await;

        let batch = probe_batch_cached_for_path(&db, vec![endpoint.clone()]).await;

        assert_eq!(batch.unanswered[SIGNED_HASH], vec![endpoint.id]);
        assert!(batch.missed.is_empty() && batch.found.is_empty());
        assert!(
            db.rows::<gradient_entity::upstream_narinfo::Entity>()
                .await
                .is_empty()
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn a_stored_body_that_no_longer_verifies_is_asked_again() {
        let (response, key) = signed_narinfo_response();
        let (_, other_key) = signed_narinfo(SIGNED_PATH);
        let (server, endpoint) = mock_upstream_with_response(response, 2).await;
        let endpoint = UpstreamEndpoint {
            public_key: Some(key),
            ..endpoint
        };
        let db = create_test_db_with_upstream_caches(&[(endpoint.id, false)]).await;

        let batch = probe_batch_cached_for_path(&db, vec![endpoint.clone()]).await;
        assert!(batch.found.contains_key(SIGNED_HASH));

        let rotated_key = UpstreamEndpoint {
            public_key: Some(other_key),
            ..endpoint
        };
        let batch = probe_batch_cached_for_path(&db, vec![rotated_key]).await;
        assert!(batch.missed.contains(SIGNED_HASH));

        server.verify().await;
        db.finish().await;
    }

    #[tokio::test]
    async fn a_never_copy_hit_wins_over_a_faster_normal_hit() {
        let (response, key) = signed_narinfo_response();
        let (normal_server, normal) = mock_upstream_with_response(response.clone(), 1).await;
        let (never_copy_server, never_copy) =
            mock_upstream_with_response(response.set_delay(Duration::from_millis(300)), 1).await;
        let normal = UpstreamEndpoint {
            public_key: Some(key.clone()),
            avg_latency_ms: Some(1.0),
            hit_rate: Some(1.0),
            ..normal
        };
        let never_copy = UpstreamEndpoint {
            public_key: Some(key),
            never_copy_to_cache: true,
            avg_latency_ms: Some(300.0),
            hit_rate: Some(0.1),
            ..never_copy
        };
        let db =
            create_test_db_with_upstream_caches(&[(normal.id, false), (never_copy.id, true)]).await;

        for _ in 0..2 {
            let batch =
                probe_batch_cached_for_path(&db, vec![normal.clone(), never_copy.clone()]).await;
            assert_eq!(batch.found[SIGNED_HASH].verified_by, never_copy.id);
        }

        let stored: Vec<_> = db
            .rows::<gradient_entity::upstream_narinfo::Entity>()
            .await
            .into_iter()
            .map(|row| (row.upstream, row.narinfo.is_some()))
            .collect();
        assert_eq!(stored, [(never_copy.id, true)]);
        normal_server.verify().await;
        never_copy_server.verify().await;
        db.finish().await;
    }

    #[tokio::test]
    async fn never_copy_hit_wins_over_stored_hit() {
        let (response, key) = signed_narinfo_response();
        let (normal_server, normal) = mock_upstream_with_response(response.clone(), 2).await;
        let (never_copy_server, never_copy) = mock_upstream_with_response(response, 1).await;
        let normal = UpstreamEndpoint {
            public_key: Some(key.clone()),
            ..normal
        };
        let never_copy = UpstreamEndpoint {
            public_key: Some(key),
            never_copy_to_cache: true,
            ..never_copy
        };
        let db =
            create_test_db_with_upstream_caches(&[(normal.id, false), (never_copy.id, true)]).await;
        let batch = probe_batch_cached_for_path(&db, vec![normal.clone()]).await;
        assert_eq!(batch.found[SIGNED_HASH].verified_by, normal.id);

        let batch = probe_batch_cached_for_path(&db, vec![normal, never_copy.clone()]).await;

        assert_eq!(batch.found[SIGNED_HASH].verified_by, never_copy.id);
        normal_server.verify().await;
        never_copy_server.verify().await;
        db.finish().await;
    }

    #[tokio::test]
    async fn three_lookups_ask_each_upstream_once() {
        let (response, key) = signed_narinfo_response();
        let (normal_server, normal) = mock_upstream_with_response(response, 1).await;
        let (never_copy_server, never_copy) =
            mock_upstream_with_response(wiremock::ResponseTemplate::new(404), 1).await;
        let normal = UpstreamEndpoint {
            public_key: Some(key.clone()),
            ..normal
        };
        let never_copy = UpstreamEndpoint {
            public_key: Some(key),
            never_copy_to_cache: true,
            ..never_copy
        };
        let db =
            create_test_db_with_upstream_caches(&[(normal.id, false), (never_copy.id, true)]).await;

        for _ in 0..3 {
            let batch =
                probe_batch_cached_for_path(&db, vec![normal.clone(), never_copy.clone()]).await;
            assert_eq!(batch.found[SIGNED_HASH].verified_by, normal.id);
        }

        normal_server.verify().await;
        never_copy_server.verify().await;
        db.finish().await;
    }

    #[tokio::test]
    async fn answers_are_keyed_by_the_mapped_hash() {
        use gradient_entity::{EXAMPLE_ORIGINAL_HASH, EXAMPLE_STORED_HASH, RotatedHashMapping};
        let (server, endpoint) =
            mock_upstream_with_response(wiremock::ResponseTemplate::new(404), 2).await;
        let db = create_test_db_with_upstream_caches(&[(endpoint.id, false)]).await;
        let rotated = StorePathMapper::for_cache(
            Arc::new(RotatedHashMapping),
            gradient_types::ids::CacheId::nil(),
        );
        let target = StorePath::from_hash_and_name_without_validation(EXAMPLE_STORED_HASH, "hello");

        for mapper in [
            identity_store_path_mapper(),
            rotated.clone(),
            identity_store_path_mapper(),
            rotated,
        ] {
            let batch = probe_batch_cached(
                &db.connection(),
                &crate::upstream::http_client_for_user_supplied_urls_allowing_loopback(),
                vec![endpoint.clone()],
                Arc::new(UpstreamQueryLimits::new(4, 4)),
                mapper,
                vec![target.clone()],
            )
            .await;
            assert!(batch.missed.contains(EXAMPLE_STORED_HASH));
        }

        let mut stored: Vec<String> = db
            .rows::<gradient_entity::upstream_narinfo::Entity>()
            .await
            .into_iter()
            .map(|row| row.store_hash)
            .collect();
        stored.sort();
        let mut expected = vec![
            EXAMPLE_ORIGINAL_HASH.to_owned(),
            EXAMPLE_STORED_HASH.to_owned(),
        ];
        expected.sort();
        assert_eq!(stored, expected);
        server.verify().await;
        db.finish().await;
    }

    #[tokio::test]
    async fn the_narinfo_proxy_reuses_a_stored_hit() {
        let (response, key) = signed_narinfo_response();
        let (server, endpoint) = mock_upstream_with_response(response, 1).await;
        let db = create_test_db_with_upstream_caches(&[(endpoint.id, false)]).await;
        let probes = vec![UpstreamProbe {
            id: endpoint.id,
            url: endpoint.url.clone(),
            public_key: key,
            credential: None,
            http1_only: false,
        }];

        for _ in 0..2 {
            let found = find_first_signed_upstream_narinfo(
                &db.connection(),
                &crate::upstream::http_client_for_user_supplied_urls_allowing_loopback(),
                &probes,
                SIGNED_HASH,
            )
            .await
            .found()
            .expect("a verified narinfo");
            assert_eq!(found.upstream, endpoint.id);
            assert_eq!(found.path_info.store_path, SIGNED_PATH);
        }

        server.verify().await;
        db.finish().await;
    }

    fn ep(latency: Option<f64>, hit: Option<f64>) -> UpstreamEndpoint {
        UpstreamEndpoint {
            id: CacheUpstreamId::now_v7(),
            url: "https://up.example/".parse().unwrap(),
            public_key: None,
            http1_only: false,
            never_copy_to_cache: false,
            avg_latency_ms: latency,
            hit_rate: hit,
            want_mass_query: false,
            nix_cache_info_fetched_at: None,
        }
    }

    fn endpoint() -> UpstreamEndpoint {
        ep(None, None)
    }

    trait EndpointBuilder {
        fn want_mass_query(self, want_mass_query: bool) -> Self;
        fn http1_only(self, http1_only: bool) -> Self;
    }

    impl EndpointBuilder for UpstreamEndpoint {
        fn want_mass_query(self, want_mass_query: bool) -> Self {
            Self {
                want_mass_query,
                ..self
            }
        }

        fn http1_only(self, http1_only: bool) -> Self {
            Self { http1_only, ..self }
        }
    }

    #[tokio::test]
    async fn a_mass_query_upstream_has_its_own_128_permits_and_others_share_32() {
        let limits = UpstreamQueryLimits::new(32, 128);
        let mass = endpoint().want_mass_query(true);
        let plain = endpoint().want_mass_query(false);
        let http1 = endpoint().want_mass_query(true).http1_only(true);
        assert_eq!(limits.lookup_semaphore(&mass).available_permits(), 128);
        assert!(Arc::ptr_eq(
            &limits.lookup_semaphore(&plain),
            &limits.lookup_semaphore(&http1)
        ));
        assert_eq!(limits.lookup_semaphore(&plain).available_permits(), 32);
        assert!(Arc::ptr_eq(
            &limits.lookup_semaphore(&mass),
            &limits.lookup_semaphore(&mass)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_lookup_that_got_no_permit_stays_unanswered_without_a_sample() {
        let upstream = endpoint();

        let result = lookup_upstream_narinfo(
            &crate::upstream::http_client_for_user_supplied_urls_allowing_loopback(),
            Arc::new(vec![upstream.clone()]),
            Arc::new(UpstreamQueryLimits::new(0, 0)),
            identity_store_path_mapper(),
            StorePath::from_hash_and_name_without_validation(SIGNED_HASH, "hello"),
        )
        .await;

        assert_eq!(result.unanswered, vec![upstream.id]);
        assert!(result.samples.is_empty());
    }

    #[test]
    fn order_endpoints_hit_rate_desc_then_latency_asc() {
        let mut v = vec![
            ep(Some(10.0), Some(0.5)),
            ep(Some(50.0), Some(0.9)),
            ep(Some(5.0), Some(0.9)),
        ];
        order_endpoints(&mut v);
        assert_eq!(v[0].hit_rate, Some(0.9));
        assert_eq!(v[0].avg_latency_ms, Some(5.0));
        assert_eq!(v[1].hit_rate, Some(0.9));
        assert_eq!(v[1].avg_latency_ms, Some(50.0));
        assert_eq!(v[2].hit_rate, Some(0.5));
    }

    #[test]
    fn order_endpoints_unknown_hit_rate_sorts_last() {
        let mut v = vec![ep(Some(1.0), None), ep(Some(99.0), Some(0.1))];
        order_endpoints(&mut v);
        assert_eq!(v[0].hit_rate, Some(0.1));
        assert_eq!(v[1].hit_rate, None);
    }

    #[test]
    fn select_best_hit_picks_lowest_latency_hit() {
        let (a, b) = (ep(None, None), ep(None, None));
        let hit = |ep: &UpstreamEndpoint| VerifiedPath {
            verified_by: ep.id,
            path: CachedPath::default(),
            narinfo: String::new(),
        };
        let results = vec![(&a, 40.0, Some(hit(&a))), (&b, 9.0, Some(hit(&b)))];
        let winner = select_best_hit(results).expect("a hit");
        assert_eq!(winner.verified_by, b.id);
    }

    #[test]
    fn select_best_hit_none_when_all_miss() {
        let a = ep(None, None);
        assert!(select_best_hit(vec![(&a, 10.0, None)]).is_none());
    }

    #[test]
    fn fold_samples_aggregates_per_upstream() {
        let a = CacheUpstreamId::now_v7();
        let samples = vec![
            ProbeSample {
                upstream: a,
                latency_ms: 10.0,
                kind: SampleKind::Hit,
            },
            ProbeSample {
                upstream: a,
                latency_ms: 20.0,
                kind: SampleKind::Miss,
            },
            ProbeSample {
                upstream: a,
                latency_ms: 5000.0,
                kind: SampleKind::Error,
            },
        ];
        let mut map = HashMap::new();
        fold_samples(&samples, &mut map);
        let acc = &map[&a];
        assert_eq!(acc.request_count, 3);
        assert_eq!(acc.narinfo_hits, 1);
        assert_eq!(acc.narinfo_misses, 1);
        assert_eq!(acc.latency_ms_sum, 5030.0);
    }

    #[tokio::test]
    async fn concurrent_probes_for_same_path_share_one_upstream_request() {
        let (body, key) = signed_narinfo(SIGNED_PATH);
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_string(body)
                    .set_delay(Duration::from_millis(50)),
            )
            .expect(1)
            .mount(&server)
            .await;
        let endpoint = UpstreamEndpoint {
            url: server.uri().parse().unwrap(),
            public_key: Some(key),
            ..ep(None, None)
        };
        let http = http_client_for_user_supplied_urls_allowing_loopback();
        let limits = Arc::new(UpstreamQueryLimits::new(16, 16));
        let mapper = StorePathMapper::for_cache(
            Arc::new(gradient_types::IdentityMapping),
            gradient_types::ids::CacheId::nil(),
        );
        let target = StorePath::parse_stored(SIGNED_PATH).expect("path");
        let endpoints = Arc::new(vec![endpoint]);

        let results = futures::future::join_all((0..10).map(|_| {
            lookup_upstream_narinfo(
                &http,
                Arc::clone(&endpoints),
                Arc::clone(&limits),
                mapper.clone(),
                target.clone(),
            )
        }))
        .await;

        assert!(results.iter().all(|res| res.best.is_some()));
        server.verify().await;
    }

    #[tokio::test]
    async fn concurrent_same_path_upstream_error_is_unanswered() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_delay(Duration::from_millis(50)))
            .expect(1)
            .mount(&server)
            .await;
        let endpoint = UpstreamEndpoint {
            url: server.uri().parse().unwrap(),
            ..ep(None, None)
        };
        let failing_id = endpoint.id;
        let http = http_client_for_user_supplied_urls_allowing_loopback();
        let limits = Arc::new(UpstreamQueryLimits::new(16, 16));
        let mapper = StorePathMapper::for_cache(
            Arc::new(gradient_types::IdentityMapping),
            gradient_types::ids::CacheId::nil(),
        );
        let target = StorePath::parse_stored(SIGNED_PATH).expect("path");
        let endpoints = Arc::new(vec![endpoint]);

        let results = futures::future::join_all((0..2).map(|_| {
            lookup_upstream_narinfo(
                &http,
                Arc::clone(&endpoints),
                Arc::clone(&limits),
                mapper.clone(),
                target.clone(),
            )
        }))
        .await;

        for res in &results {
            assert!(res.best.is_none());
            assert!(res.missed_upstreams.is_empty());
            assert_eq!(res.unanswered, vec![failing_id]);
        }
        server.verify().await;
    }

    #[tokio::test]
    async fn racing_upstreams_returns_on_first_hit_without_waiting_for_slow_peer() {
        let (body, key) = signed_narinfo(SIGNED_PATH);
        let fast_server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(body.clone()))
            .mount(&fast_server)
            .await;
        let slow_server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_string(body)
                    .set_delay(Duration::from_millis(1200)),
            )
            .mount(&slow_server)
            .await;
        let fast = UpstreamEndpoint {
            url: fast_server.uri().parse().unwrap(),
            public_key: Some(key.clone()),
            ..ep(None, None)
        };
        let slow = UpstreamEndpoint {
            url: slow_server.uri().parse().unwrap(),
            public_key: Some(key),
            ..ep(None, None)
        };

        let started = Instant::now();
        let res = lookup(vec![fast.clone(), slow]).await;
        let elapsed = started.elapsed();

        assert_eq!(res.best.expect("fast hit").verified_by, fast.id);
        assert!(
            elapsed < Duration::from_millis(600),
            "raced lookup waited for slow upstream: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn miss_asks_remaining_caches_at_once() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut server = tokio::task::JoinSet::new();
        server.spawn(async move {
            let mut responses = tokio::task::JoinSet::new();
            let all_remaining_requests_arrived = Arc::new(tokio::sync::Barrier::new(5));
            loop {
                let (mut connection, _) = listener.accept().await.unwrap();
                let all_remaining_requests_arrived = Arc::clone(&all_remaining_requests_arrived);
                responses.spawn(async move {
                    let mut request = [0; 4096];
                    let length = connection.read(&mut request).await.unwrap();
                    if !request[..length].starts_with(b"GET /best/") {
                        all_remaining_requests_arrived.wait().await;
                    }
                    let response =
                        b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                    connection.write_all(response).await.unwrap();
                });
            }
        });
        let endpoints: Vec<UpstreamEndpoint> = ["best", "b", "c", "d", "e", "f"]
            .into_iter()
            .map(|name| UpstreamEndpoint {
                url: format!("http://{address}/{name}/").parse().unwrap(),
                ..endpoint().want_mass_query(true)
            })
            .collect();

        let result = lookup(endpoints).await;

        assert_eq!(result.missed_upstreams.len(), 6);
        assert!(result.unanswered.is_empty());
    }

    #[tokio::test]
    async fn store_path_lookup_waits_one_slot_at_a_time() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let second_request = Arc::new(Semaphore::new(0));
        let answers = Arc::new(Semaphore::new(1));
        let mut server = tokio::task::JoinSet::new();
        let (seen, arrived, allowed) = (requests.clone(), second_request.clone(), answers.clone());
        server.spawn(async move {
            loop {
                let (mut connection, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                assert!(connection.read(&mut request).await.unwrap() > 0);
                if seen.fetch_add(1, Ordering::SeqCst) == 1 {
                    arrived.add_permits(1);
                }
                allowed.acquire().await.unwrap().forget();
                let response =
                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                connection.write_all(response).await.unwrap();
            }
        });
        let endpoints: Vec<UpstreamEndpoint> = (0..6)
            .map(|_| UpstreamEndpoint {
                url: format!("http://{address}/").parse().unwrap(),
                ..endpoint()
            })
            .collect();
        let limits = Arc::new(UpstreamQueryLimits::new(1, 1));
        let shared_slots = limits.lookup_semaphore(&endpoints[0]);

        let mut lookup = tokio::task::JoinSet::new();
        lookup.spawn(async move {
            lookup_upstream_narinfo(
                &crate::upstream::http_client_for_user_supplied_urls_allowing_loopback(),
                Arc::new(endpoints),
                limits,
                identity_store_path_mapper(),
                StorePath::parse_stored(SIGNED_PATH).expect("path"),
            )
            .await
        });
        second_request.acquire().await.unwrap().forget();
        let mut other_lookup = Box::pin(shared_slots.acquire_owned());
        assert!(futures::poll!(other_lookup.as_mut()).is_pending());
        answers.add_permits(5);
        let other_slot = other_lookup.await.unwrap();

        assert_eq!(requests.load(Ordering::SeqCst), 2);
        drop(other_slot);
        let result = lookup.join_next().await.unwrap().unwrap();
        assert_eq!(result.missed_upstreams.len(), 6);
    }

    #[tokio::test]
    async fn best_rated_cache_hit_skips_other_caches() {
        let (body, key) = signed_narinfo(SIGNED_PATH);
        let best_server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(body))
            .mount(&best_server)
            .await;
        let other_server = wiremock::MockServer::start().await;
        let best = UpstreamEndpoint {
            url: best_server.uri().parse().unwrap(),
            public_key: Some(key),
            ..endpoint()
        };
        let mut endpoints = vec![best.clone()];
        endpoints.extend((0..5).map(|_| UpstreamEndpoint {
            url: other_server.uri().parse().unwrap(),
            ..endpoint()
        }));

        let result = lookup(endpoints).await;

        assert_eq!(result.best.expect("hit").verified_by, best.id);
        assert!(other_server.received_requests().await.unwrap().is_empty());
    }
}
