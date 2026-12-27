/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#[macro_use]
pub mod patch;

pub mod access;
pub mod api_spec;
pub mod api_typescript;
pub mod audit;
mod authenticated_nix_grpc_store_routes;
pub mod authorization;
pub(crate) mod client_ip;
pub mod endpoints;
pub mod error;
pub mod extractors;
pub mod helpers;
pub mod invite_policy;
pub mod ip_allowlist;
mod live_log_readers;
pub mod lookup;
pub mod metrics_scope;
pub mod names;
mod open_connection_limits;
pub mod otlp;
pub(crate) mod password_hashing_and_wrong_sign_in_attempts;
pub mod permissions;
pub mod refusal;
pub mod resource;
mod routes;
pub mod scim;
pub mod scope;
mod store_paths;
mod upload_body;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, FromRef, MatchedPath};
use axum::response::IntoResponse;
use axum::{Router, middleware};
use bytes::Bytes;
use governor::RateLimiter;
use governor::clock::Clock;
use governor::middleware::{NoOpMiddleware, RateLimitingMiddleware};
use governor::state::keyed::ShrinkableKeyedStateStore;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue, Request, Response};
use ipnet::IpNet;
use std::any::Any;
use std::cell::RefCell;
use std::hash::Hash;
use std::net::IpAddr;
use std::time::Duration;
use tower_governor::GovernorLayer;
use tower_governor::errors::GovernorError;
use tower_governor::governor::{GovernorConfig, GovernorConfigBuilder};
use tower_governor::key_extractor::KeyExtractor;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::classify::ServerErrorsFailureClass;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::request_id::{
    MakeRequestId, PropagateRequestIdLayer, RequestId, SetRequestIdLayer,
};
use tower_http::trace::TraceLayer;
use tracing::Span;
use uuid::Uuid;

use authorization::{RateLimitBucketOwner, WebSocketCredentialRecheckDependencies};
use endpoints::caches::binary_cache_browser_redirect;
use endpoints::{handle_404, metrics};
use error::WebError;
use gradient_core::{InitError, ServerState};
use gradient_db::fleet_pass::{FleetPass, OncePerPeriodPass};
use gradient_db::server_instance::LockedServerInstance;
use gradient_scheduler::Scheduler;
use gradient_util::supervision::ChildSpec;
use gradient_wire::{PerIpLimiter, ProtoLimiter};
use std::sync::Arc;

const NAR_UPLOAD_CHUNK_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
struct ClientIpKey {
    trusted_proxies: Arc<[IpNet]>,
}

impl KeyExtractor for ClientIpKey {
    type Key = IpAddr;

    fn extract<T>(&self, req: &Request<T>) -> Result<Self::Key, GovernorError> {
        Ok(gradient_util::net::rate_limit_key_for_client_ip(
            self.exact_client_ip_address(req),
        ))
    }
}

impl ClientIpKey {
    fn exact_client_ip_address<T>(&self, req: &Request<T>) -> IpAddr {
        let peer = client_ip::read_tcp_peer_ip_from_extensions(req.extensions());
        client_ip::resolve_client_ip(req.headers(), peer, &self.trusted_proxies)
    }
}

async fn acquire_worker_websocket_connection_slot(
    axum::extract::State((key, limiter)): axum::extract::State<(ClientIpKey, Arc<PerIpLimiter>)>,
    mut req: Request<Body>,
    next: middleware::Next,
) -> axum::response::Response {
    let Some(slot) = limiter.try_acquire(key.exact_client_ip_address(&req)) else {
        return (
            http::StatusCode::SERVICE_UNAVAILABLE,
            [(http::header::RETRY_AFTER, "10")],
            "too many proto connections from this address",
        )
            .into_response();
    };
    req.extensions_mut().insert(Arc::new(slot));
    next.run(req).await
}

async fn warn_lost_webhook(
    req: axum::extract::Request,
    next: middleware::Next,
) -> axum::response::Response {
    let path = req.uri().path().to_owned();
    let response = next.run(req).await;
    let status = response.status();
    if matches!(
        status,
        http::StatusCode::PAYLOAD_TOO_LARGE | http::StatusCode::TOO_MANY_REQUESTS
    ) {
        tracing::warn!(
            %status,
            path,
            "The server rejected a webhook request. The event is lost unless the sender resends it. Raise http.max_request_size on status 413."
        );
    }
    response
}

#[derive(Debug, Clone, Copy, Default)]
struct MakeRequestUuid;

impl MakeRequestId for MakeRequestUuid {
    fn make_request_id<B>(&mut self, _request: &Request<B>) -> Option<RequestId> {
        let id = Uuid::now_v7().to_string();
        let value = HeaderValue::from_str(&id).ok()?;
        Some(RequestId::new(value))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum RateLimitCallerKey {
    Caller(RateLimitBucketOwner),
    Ip(IpAddr),
}

#[derive(Debug, Clone)]
struct RateLimitBucketOwnerOrClientIpKey {
    client_ip: ClientIpKey,
}

impl KeyExtractor for RateLimitBucketOwnerOrClientIpKey {
    type Key = RateLimitCallerKey;

    fn extract<T>(&self, req: &Request<T>) -> Result<Self::Key, GovernorError> {
        match RateLimitBucketOwner::from_request_extensions(req.extensions()) {
            Some(owner) => Ok(RateLimitCallerKey::Caller(owner)),
            None => self.client_ip.extract(req).map(RateLimitCallerKey::Ip),
        }
    }
}

fn remove_fresh_rate_limiter_keys_and_shrink<K, S, C, M>(limiter: &RateLimiter<K, S, C, M>)
where
    K: Hash,
    S: ShrinkableKeyedStateStore<K>,
    C: Clock,
    M: RateLimitingMiddleware<C::Instant>,
{
    limiter.retain_recent();
    limiter.shrink_to_fit();
}

#[derive(Default)]
struct RateLimiterKeyCleanupList {
    rate_limiter_cleanup_closures: RefCell<Vec<Box<dyn Fn() + Send>>>,
}

impl RateLimiterKeyCleanupList {
    fn record_rate_limiter_key_cleanup<K>(&self, config: &GovernorConfig<K, NoOpMiddleware>)
    where
        K: KeyExtractor,
        K::Key: Send + Sync + 'static,
    {
        let limiter = Arc::clone(config.limiter());
        self.rate_limiter_cleanup_closures
            .borrow_mut()
            .push(Box::new(move || {
                remove_fresh_rate_limiter_keys_and_shrink(&limiter)
            }));
    }

    fn add_minute_cleanup_closure(&self, cleanup: impl Fn() + Send + 'static) {
        self.rate_limiter_cleanup_closures
            .borrow_mut()
            .push(Box::new(cleanup));
    }

    fn run_all_cleanup_functions(&self) {
        for cleanup in self.rate_limiter_cleanup_closures.borrow().iter() {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(cleanup)).is_err() {
                tracing::error!(
                    "A panic happened in a cleanup closure for the rate limiter. The other cleanup closures still run."
                );
            }
        }
    }
}

fn start_task_that_removes_expired_rate_limit_keys_each_minute_until_server_shutdown(
    shutdown: &gradient_util::shutdown::Shutdown,
    rate_limiter_cleanup_functions: RateLimiterKeyCleanupList,
) {
    let server_shutdown_cancellation_token = shutdown.token();
    shutdown.spawn(async move {
        let mut minute_interval = tokio::time::interval(Duration::from_secs(60));
        loop {
            tokio::select! {
                () = server_shutdown_cancellation_token.cancelled() => break,
                _ = minute_interval.tick() => rate_limiter_cleanup_functions.run_all_cleanup_functions(),
            }
        }
    });
}

fn rate_limit<K>(
    key: &K,
    refill: Duration,
    burst: u32,
    rate_limiter_cleanup_functions: &RateLimiterKeyCleanupList,
) -> Result<Arc<GovernorConfig<K, NoOpMiddleware>>, InitError>
where
    K: KeyExtractor,
    K::Key: Send + Sync + 'static,
{
    let config = GovernorConfigBuilder::default()
        .period(refill)
        .burst_size(burst)
        .key_extractor(key.clone())
        .finish()
        .ok_or_else(|| InitError::NetworkConfig("invalid rate-limit configuration".into()))?;
    rate_limiter_cleanup_functions.record_rate_limiter_key_cleanup(&config);

    Ok(Arc::new(config))
}

impl FromRef<Arc<ServerState>> for WebSocketCredentialRecheckDependencies {
    fn from_ref(state: &Arc<ServerState>) -> Self {
        Self {
            web_db: state.web_db.clone(),
            trust: state.config.trust.clone(),
            jwt_secret: state.jwt_secret.clone(),
            last_used_stamps: Arc::clone(&state.memory.last_used_stamps),
            events: state.events.clone(),
        }
    }
}

pub fn create_router(state: Arc<ServerState>) -> Result<Router, InitError> {
    let scheduler = Arc::new(Scheduler::new(Arc::clone(&state)));
    scheduler.start();
    let proto_limiter = Arc::new(ProtoLimiter::new(state.config.proto.max_connections.get()));
    create_router_with_scheduler(
        state,
        scheduler,
        gradient_proto::SessionsHandle::new(),
        proto_limiter,
    )
}

pub fn create_router_with_scheduler(
    state: Arc<ServerState>,
    scheduler: Arc<Scheduler>,
    sessions: Arc<gradient_proto::SessionsHandle>,
    proto_limiter: Arc<ProtoLimiter>,
) -> Result<Router, InitError> {
    let build_invalid_serve_url_startup_error = || {
        InitError::NetworkConfig(format!(
            "invalid serve_url: {}",
            state.config.server.serve_url
        ))
    };
    let server_public_url_origin =
        authorization::ServeUrlOrigin::parse(&state.config.server.serve_url)
            .ok_or_else(build_invalid_serve_url_startup_error)?;
    let cors_allow_origin = AllowOrigin::exact(
        http::HeaderValue::try_from(server_public_url_origin.ascii_serialization())
            .map_err(|_| build_invalid_serve_url_startup_error())?,
    );

    let cors = CorsLayer::new()
        .allow_origin(cors_allow_origin)
        .allow_headers(vec![AUTHORIZATION, ACCEPT, CONTENT_TYPE])
        .allow_credentials(true);

    let trace = TraceLayer::new_for_http()
        .make_span_with(|request: &Request<Body>| {
            let request_id = request
                .headers()
                .get("x-request-id")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let route = request
                .extensions()
                .get::<MatchedPath>()
                .map(MatchedPath::as_str)
                .unwrap_or_else(|| request.uri().path());
            tracing::info_span!(
                "http_request",
                method = %request.method(),
                route = %route,
                request_id = %request_id,
            )
        })
        .on_request(|request: &Request<Body>, _span: &Span| {
            tracing::debug!(
                path = request.uri().path(),
                "request started",
            )
        })
        .on_response(
            |_response: &Response<Body>, latency: Duration, _span: &Span| {
                tracing::debug!(latency_ms = u64::try_from(latency.as_millis()).unwrap_or(u64::MAX), "response generated")
            },
        )
        .on_body_chunk(|chunk: &Bytes, _latency: Duration, _span: &Span| {
            tracing::trace!(bytes = chunk.len(), "sending chunk")
        })
        .on_eos(
            |_trailers: Option<&HeaderMap>, stream_duration: Duration, _span: &Span| {
                tracing::debug!(
                    duration_ms = u64::try_from(stream_duration.as_millis()).unwrap_or(u64::MAX),
                    "stream closed",
                )
            },
        )
        .on_failure(
            |error: ServerErrorsFailureClass, _latency: Duration, _span: &Span| {
                tracing::debug!(error = ?error, "request failed")
            },
        );

    let key = ClientIpKey {
        trusted_proxies: state.config.network.trusted_proxies.clone().into(),
    };
    let rate_limiter_cleanup_functions = RateLimiterKeyCleanupList::default();
    let caller_limit = rate_limit(
        &RateLimitBucketOwnerOrClientIpKey {
            client_ip: key.clone(),
        },
        Duration::from_millis(200),
        150,
        &rate_limiter_cleanup_functions,
    )?;
    let rate_limit =
        |refill, burst| rate_limit(&key, refill, burst, &rate_limiter_cleanup_functions);
    let wrong_password_counts_by_account = Arc::new(
        password_hashing_and_wrong_sign_in_attempts::WrongPasswordAttemptCountsAndLastAttemptTimesByCounterKey::default(),
    );
    rate_limiter_cleanup_functions
        .add_minute_cleanup_closure(endpoints::caches::remove_unused_client_networks);
    rate_limiter_cleanup_functions.add_minute_cleanup_closure({
        let wrong_password_counts_by_account = Arc::clone(&wrong_password_counts_by_account);
        move || {
            wrong_password_counts_by_account
                .remove_wrong_attempt_entries_older_than_24_hours(std::time::Instant::now())
        }
    });

    let limits = routes::BodyLimits::from_config(&state.config);
    let (auth_api, _) = routes::auth_api(&limits).split_for_parts();
    let auth_api = auth_api
        .route_layer(GovernorLayer::new(Arc::clone(&caller_limit)))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            authorization::authorize,
        ));

    let (account_api, _) = routes::account_api().split_for_parts();
    let account_api = account_api
        .route_layer(middleware::from_fn(
            authorization::require_session_authentication,
        ))
        .route_layer(GovernorLayer::new(Arc::clone(&caller_limit)))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            authorization::authorize,
        ))
        .layer(axum::Extension(Arc::clone(
            &wrong_password_counts_by_account,
        )));

    let (browser_session_account_api, _) = routes::browser_session_account_api().split_for_parts();
    let browser_session_account_api = browser_session_account_api
        .route_layer(middleware::from_fn(
            authorization::require_browser_session_authentication,
        ))
        .route_layer(middleware::from_fn(
            authorization::require_session_authentication,
        ))
        .route_layer(GovernorLayer::new(Arc::clone(&caller_limit)))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            authorization::authorize,
        ))
        .layer(axum::Extension(Arc::clone(
            &wrong_password_counts_by_account,
        )));

    let (optional_api, _) = routes::optional_api().split_for_parts();
    let optional_api = optional_api
        .route_layer(GovernorLayer::new(Arc::clone(&caller_limit)))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            authorization::authorize_optional,
        ));

    let (optional_sign_in_read_routes, _) =
        routes::optional_sign_in_read_routes().split_for_parts();
    let optional_sign_in_read_routes = optional_sign_in_read_routes
        .route_layer(GovernorLayer::new(Arc::clone(&caller_limit)))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            authorization::authorize_optional,
        ))
        .route_layer(axum::Extension(authorization::AllowProjectOrCacheKey));

    let (required_signin_action_api_routes, _) =
        routes::required_signin_action_api_routes().split_for_parts();
    let required_signin_action_api_routes = required_signin_action_api_routes
        .route_layer(GovernorLayer::new(Arc::clone(&caller_limit)))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            authorization::authorize,
        ))
        .route_layer(axum::Extension(authorization::AllowProjectOrCacheKey));

    let (token_query_api, _) =
        routes::router_of_routes_accepting_token_query_credential().split_for_parts();
    let token_query_api = token_query_api
        .route_layer(GovernorLayer::new(Arc::clone(&caller_limit)))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            authorization::authorize_optional,
        ))
        .route_layer(middleware::from_fn(
            authorization::move_token_query_parameter_into_authorization_header,
        ))
        .route_layer(axum::Extension(authorization::AllowProjectOrCacheKey));

    let (auth_sensitive, _) = routes::auth_sensitive().split_for_parts();
    let auth_sensitive = auth_sensitive
        .route_layer(GovernorLayer::new(rate_limit(Duration::from_secs(6), 5)?))
        .layer(axum::Extension(Arc::clone(
            &wrong_password_counts_by_account,
        )));

    let (provider_callback_routes, _) = routes::provider_callback_routes().split_for_parts();
    let provider_callback_routes = provider_callback_routes
        .route_layer(GovernorLayer::new(rate_limit(Duration::from_secs(1), 30)?));

    let (cli_device_poll_routes, _) = routes::cli_device_poll_routes().split_for_parts();
    let cli_device_poll_routes = cli_device_poll_routes
        .route_layer(GovernorLayer::new(rate_limit(Duration::from_secs(1), 10)?));

    let (username_availability_api, _) = routes::username_availability_api().split_for_parts();
    let username_availability_api = username_availability_api
        .route_layer(GovernorLayer::new(rate_limit(Duration::from_secs(2), 15)?));

    let (webhook_routes, _) = routes::webhook_routes().split_for_parts();
    let webhook_routes = webhook_routes
        .route_layer(GovernorLayer::new(rate_limit(
            Duration::from_millis(20),
            1500,
        )?))
        .route_layer(middleware::from_fn(warn_lost_webhook));

    let (open_api, _) = routes::open_api().split_for_parts();
    let open_api = open_api.route_layer(GovernorLayer::new(Arc::clone(&caller_limit)));

    let mut api = Router::new()
        .merge(auth_api)
        .merge(account_api)
        .merge(browser_session_account_api)
        .merge(optional_api)
        .merge(optional_sign_in_read_routes)
        .merge(required_signin_action_api_routes)
        .merge(token_query_api)
        .merge(auth_sensitive)
        .merge(provider_callback_routes)
        .merge(cli_device_poll_routes)
        .merge(username_availability_api)
        .merge(open_api);
    if state.config.server.public_listing {
        let (public_listing_api, _) = routes::public_listing_api().split_for_parts();
        api = api
            .merge(public_listing_api.route_layer(GovernorLayer::new(Arc::clone(&caller_limit))));
    }

    let (cache_upload_api, _) = routes::cache_upload_api(&limits).split_for_parts();
    let cache_upload_api = cache_upload_api
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            authorization::authorize,
        ))
        .route_layer(GovernorLayer::new(rate_limit(
            Duration::from_millis(2),
            10_000,
        )?))
        .route_layer(axum::Extension(authorization::AllowProjectOrCacheKey));

    let api = api
        .route_layer(GovernorLayer::new(rate_limit(
            Duration::from_millis(20),
            1500,
        )?))
        .merge(cache_upload_api)
        .merge(webhook_routes);
    let api = api.route_layer(axum::middleware::from_fn(metrics::track_http_metrics));
    let api = api.layer(DefaultBodyLimit::max(
        state.config.http.max_request_size.get(),
    ));

    let mut app = Router::new()
        .nest("/api/v1", api)
        .merge(
            routes::proto_api()
                .split_for_parts()
                .0
                .route_layer(GovernorLayer::new(rate_limit(
                    Duration::from_millis(200),
                    150,
                )?))
                .route_layer(middleware::from_fn_with_state(
                    (
                        key.clone(),
                        Arc::new(PerIpLimiter::new(
                            state.config.proto.max_connections_per_ip.get(),
                        )),
                    ),
                    acquire_worker_websocket_connection_slot,
                )),
        )
        .layer(axum::Extension(Arc::clone(&scheduler)))
        .layer(axum::Extension(Arc::clone(&proto_limiter)))
        .layer(axum::Extension(Arc::clone(&sessions)))
        .layer(axum::Extension(Arc::<
            endpoints::evals::report_limits_and_permits::ReportLimit,
        >::default()));

    if state.config.metrics.is_some() {
        let (metrics_route, _) = routes::metrics_api().split_for_parts();
        let metrics_route = metrics_route
            .route_layer(middleware::from_fn_with_state(
                Arc::clone(&state),
                endpoints::metrics::metrics_auth,
            ))
            .route_layer(GovernorLayer::new(rate_limit(Duration::from_secs(1), 5)?))
            .layer(axum::Extension(Arc::clone(&scheduler)));
        app = app.merge(metrics_route);
    }

    let http = &state.config.http;
    let visitor_state = state.with_visitor_pool();
    let nar_cache_limit = || {
        rate_limit(
            Duration::from_secs(1) / http.cache_requests_per_second.get(),
            http.cache_request_burst.get(),
        )
    };
    let (cache_metadata_routes, _) = routes::cache_metadata_routes().split_for_parts();
    let (narinfo_routes, _) = routes::narinfo_routes().split_for_parts();
    let (cache_routes, _) = routes::cache_routes().split_for_parts();
    let cache_routes = cache_routes
        .merge(
            cache_metadata_routes.route_layer(middleware::from_fn_with_state(
                Arc::clone(&visitor_state),
                binary_cache_browser_redirect::redirect_browser_to_cache_frontend_page,
            )),
        )
        .merge(narinfo_routes.route_layer(middleware::from_fn_with_state(
            Arc::clone(&visitor_state),
            binary_cache_browser_redirect::redirect_browser_to_cached_store_path_page,
        )))
        .route_layer(GovernorLayer::new(nar_cache_limit()?));

    let (cache_nar_file_listing_route, _) =
        routes::cache_nar_file_listing_route().split_for_parts();
    let (cache_inspect, _) = routes::cache_inspect().split_for_parts();
    let cache_inspect = cache_inspect
        .merge(
            cache_nar_file_listing_route.route_layer(middleware::from_fn_with_state(
                Arc::clone(&visitor_state),
                binary_cache_browser_redirect::redirect_browser_from_nar_listing_to_store_path_page,
            )),
        )
        .route_layer(GovernorLayer::new(rate_limit(
            Duration::from_millis(333),
            180,
        )?));

    let (cache_log, _) = routes::cache_log().split_for_parts();
    let cache_log = cache_log.route_layer(GovernorLayer::new(rate_limit(
        Duration::from_millis(333),
        900,
    )?));

    let cache_connection_limits = Arc::new(endpoints::caches::proto::ProtoConnectionLimits::new(
        Arc::clone(&proto_limiter),
        state
            .config
            .proto
            .anonymous_cache_max_connections_per_ip
            .get(),
    ));
    let (cache_proto_route, _) = routes::cache_proto_route().split_for_parts();
    let cache_proto_route = cache_proto_route
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&visitor_state),
            authorization::authorize_optional,
        ))
        .route_layer(GovernorLayer::new(nar_cache_limit()?))
        .layer(axum::Extension(authorization::AllowProjectOrCacheKey))
        .layer(axum::Extension(cache_connection_limits))
        .layer(axum::Extension(Arc::clone(&sessions)));

    let (channel_routes, _) = routes::channel_routes().split_for_parts();
    let channel_routes = channel_routes
        .route_layer(middleware::map_response(
            endpoints::channels::add_basic_auth_challenge,
        ))
        .route_layer(GovernorLayer::new(nar_cache_limit()?));

    app = app.merge(
        cache_routes
            .merge(cache_inspect)
            .merge(cache_log)
            .merge(cache_proto_route)
            .merge(channel_routes)
            .with_state(visitor_state),
    );

    if let Some(scim) = &state.config.scim {
        let token = authorization::ScimBearerTokenSha256Digest::load(&scim.token_file)
            .map_err(InitError::ScimToken)?;
        let (scim_routes, _) = routes::scim_routes().split_for_parts();
        let scim_routes = scim_routes
            .route_layer(middleware::from_fn_with_state(
                token,
                authorization::authorize_scim,
            ))
            .route_layer(GovernorLayer::new(rate_limit(
                Duration::from_millis(100),
                100,
            )?));
        app = app.nest("/scim/v2", scim_routes);
    }

    if state.config.ssh.enable {
        let authenticator = authenticated_nix_grpc_store_routes::GrpcCallerAuthenticator {
            credential_recheck_dependencies: WebSocketCredentialRecheckDependencies::from_ref(
                &state,
            ),
            trusted_proxies: state.config.network.trusted_proxies.clone(),
            handles: gradient_ssh::SshHandles::from_state(&state, scheduler),
            concurrent_open_grpc_call_limiter_per_credential: Default::default(),
            build_quotas: Default::default(),
        };
        app = authenticated_nix_grpc_store_routes::add_grpc_nix_store_service_routes_to_router(
            app,
            authenticator,
            Arc::clone(&caller_limit),
        );
    }
    start_task_that_removes_expired_rate_limit_keys_each_minute_until_server_shutdown(
        &state.shutdown,
        rate_limiter_cleanup_functions,
    );

    Ok(app
        .fallback(handle_404)
        .layer(middleware::from_fn(
            authorization::reject_cross_origin_session_writes,
        ))
        .layer(axum::Extension(server_public_url_origin))
        .layer(axum::Extension(Arc::new(
            open_connection_limits::OpenConnectionLimits::from_config(&state.config.http),
        )))
        .layer(axum::Extension(Arc::new(
            live_log_readers::LiveLogReaders::default(),
        )))
        .layer(CatchPanicLayer::custom(|_: Box<dyn Any + Send>| {
            WebError::Internal(anyhow::anyhow!("request handler panicked")).into_response()
        }))
        .layer(cors)
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(trace)
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .with_state(state))
}

/// Nagle is disabled on every accepted connection. It would hold a small `/proto` control frame
/// back until the peer's delayed ACK. The concrete return type is required because
/// `ConnectInfo<SocketAddr>` is resolving through an impl for `TapIo<L, F>`.
fn tuned_listener(
    listener: tokio::net::TcpListener,
) -> axum::serve::TapIo<tokio::net::TcpListener, fn(&mut tokio::net::TcpStream)> {
    use axum::serve::ListenerExt;
    fn tap(stream: &mut tokio::net::TcpStream) {
        gradient_util::net::disable_nagle(stream);
        gradient_util::net::enable_keepalive(stream);
    }
    listener.tap_io(tap as fn(&mut tokio::net::TcpStream))
}

pub async fn bind_http_server_tcp_listener(
    state: &ServerState,
) -> std::io::Result<tokio::net::TcpListener> {
    let server_url = format!(
        "{}:{}",
        state.config.server.listen_addr, state.config.server.port
    );
    tokio::net::TcpListener::bind(&server_url)
        .await
        .inspect_err(|e| tracing::error!(addr = %server_url, error = %e, "Failed to bind listener"))
}

async fn start_background_services(
    state: &Arc<ServerState>,
    scheduler: &Arc<Scheduler>,
    sessions: &Arc<gradient_proto::SessionsHandle>,
    proto_limiter: &Arc<ProtoLimiter>,
) -> std::io::Result<()> {
    scheduler.start();
    gradient_db::instance_event_batches::start_event_replication(&state.db());
    let mut services = vec![
        ChildSpec::pass(OncePerPeriodPass::new(
            FleetPass::Retention,
            state.db(),
            gradient_db::maintenance::retention::Retention::new(state.db()),
        )),
        ChildSpec::pass(OncePerPeriodPass::new(
            FleetPass::Rollup,
            state.db(),
            gradient_db::metrics::rollup::Rollup::new(state.db()),
        )),
        ChildSpec::pass(OncePerPeriodPass::new(
            FleetPass::PastCountRecalculation,
            state.db(),
            gradient_db::metrics::rollup_backfill::PastCountRecalculation::new(state.db()),
        )),
        ChildSpec::pass(OncePerPeriodPass::new(
            FleetPass::CacheUsageRecount,
            state.db(),
            gradient_db::caches::usage::CacheUsageRecount::new(state.db()),
        )),
        ChildSpec::pass(OncePerPeriodPass::new(
            FleetPass::YearlyInstanceRecapSnapshot,
            state.db(),
            gradient_db::yearly_instance_summary::YearlyInstanceRecapSnapshotCreationJob::new(
                state.db(),
            ),
        )),
        ChildSpec::pass(OncePerPeriodPass::new(
            FleetPass::CreateUntrackedRepositoryTasks,
            state.db(),
            endpoints::git_host_hooks::CreateUntrackedRepositoryTasks::new(
                state.db(),
                Arc::clone(&state.memory.flake_nix_presence),
            ),
        )),
        ChildSpec::pass(gradient_db::metrics::cache_traffic::CacheMetricFlush::new(
            state.db(),
            Arc::clone(&state.memory.cache_traffic),
        )),
        ChildSpec::pass(gradient_db::metrics::infra::InfraMetricFlush::new(
            state.db(),
        )),
        sessions.child_spec(Arc::clone(scheduler)),
        gradient_proto::outbound::outbound_websocket_worker_loop_child_spec(
            state,
            Arc::clone(scheduler),
            Arc::clone(sessions),
            Arc::clone(proto_limiter),
        ),
    ];
    services.extend(
        otlp::build_otlp_exporter_child_spec(state, Arc::clone(scheduler))
            .map_err(std::io::Error::other)?,
    );
    for service in services {
        state
            .shutdown
            .supervise_now(service)
            .await
            .map_err(std::io::Error::other)?;
    }

    gradient_db::metrics::cache_traffic::flush_on_shutdown(
        state.db(),
        Arc::clone(&state.memory.cache_traffic),
    );
    gradient_db::metrics::infra::flush_on_shutdown(state.db());
    Ok(())
}

pub async fn serve_web(
    state: Arc<ServerState>,
    scheduler: Arc<Scheduler>,
    listener: tokio::net::TcpListener,
    server_instance: Arc<LockedServerInstance>,
) -> std::io::Result<()> {
    let sessions = gradient_proto::SessionsHandle::new();
    let proto_limiter = Arc::new(ProtoLimiter::new(state.config.proto.max_connections.get()));
    let app = create_router_with_scheduler(
        Arc::clone(&state),
        Arc::clone(&scheduler),
        Arc::clone(&sessions),
        Arc::clone(&proto_limiter),
    )
    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;

    match scheduler
        .draining
        .reload_from_postgres(&state.worker_db)
        .await
    {
        Ok(true) => tracing::warn!(
            "Fleet-wide draining is on. Server instances don't hand out new jobs until a superuser ends draining."
        ),
        Ok(false) => {}
        Err(e) => tracing::error!(error = ?e, "Failed to read the fleet draining state."),
    }

    endpoints::github_app_page_url_from_cache_or_refresh_in_background(
        state.config.github_app.as_ref(),
        &state.user_supplied_url_http_client,
        &state.memory.github_app_page_url,
        &state.shutdown,
    );
    start_background_services(&state, &scheduler, &sessions, &proto_limiter).await?;

    let listener = tuned_listener(listener);
    sd_notify::notify(&[sd_notify::NotifyState::Ready])?;

    let shutdown = state.shutdown.clone();
    install_signal_handler(shutdown.clone());

    let drain_token = shutdown.token();
    let serve = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move { drain_token.cancelled().await });
    let serve_result = tokio::select! {
        result = std::future::IntoFuture::into_future(serve) => result,
        () = shutdown.wait_until_shutdown_deadline_passed() => {
            tracing::warn!("The shutdown deadline discarded HTTP connections that were still open.");
            Ok(())
        }
    };

    shutdown
        .cancel_and_drain(gradient_util::supervision::GRACEFUL_SERVER_SHUTDOWN_TIME_BUDGET)
        .await;

    server_instance
        .release_lock_and_close_connection()
        .await
        .map_err(std::io::Error::other)?;
    tracing::info!(
        server_instance = %server_instance.id(),
        "released liveness lock. another server instance or the next startup can stop this instance and requeue its jobs"
    );

    serve_result
}

fn install_signal_handler(shutdown: gradient_util::shutdown::Shutdown) {
    let trigger = shutdown.clone();
    shutdown.spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigterm = match signal(SignalKind::terminate()) {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!(error = %e, "failed to install SIGTERM handler");
                    return;
                }
            };
            tokio::select! {
                _ = tokio::signal::ctrl_c() => tracing::info!("received SIGINT, shutting down"),
                _ = sigterm.recv() => tracing::info!("received SIGTERM, shutting down"),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            tracing::info!("received Ctrl-C, shutting down");
        }
        trigger.cancel();
    });
}

#[cfg(test)]
mod tests {
    use super::tuned_listener;

    #[test]
    fn drops_rate_limiter_key_after_period_with_fake_clock() {
        use super::remove_fresh_rate_limiter_keys_and_shrink;
        use governor::clock::FakeRelativeClock;
        use governor::{Quota, RateLimiter};
        use std::net::{IpAddr, Ipv4Addr};
        use std::time::Duration;

        let period = Duration::from_secs(6);
        let clock = FakeRelativeClock::default();
        let limiter = RateLimiter::hashmap_with_clock(
            Quota::with_period(period).expect("a non-zero period"),
            clock.clone(),
        );
        let client = IpAddr::V4(Ipv4Addr::LOCALHOST);

        assert!(limiter.check_key(&client).is_ok());
        remove_fresh_rate_limiter_keys_and_shrink(&limiter);
        assert_eq!(limiter.len(), 1);

        clock.advance(2 * period);
        remove_fresh_rate_limiter_keys_and_shrink(&limiter);
        assert!(limiter.is_empty());
    }
    use axum::serve::Listener as _;
    use tokio::net::{TcpListener, TcpStream};

    #[test]
    fn one_panicking_cleanup_closure_does_not_stop_other_closures_and_next_round_runs_all_again() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cleanup_closures_under_test = super::RateLimiterKeyCleanupList {
            rate_limiter_cleanup_closures: Default::default(),
        };
        let non_panicking_cleanup_run_count = Arc::new(AtomicUsize::new(0));
        cleanup_closures_under_test
            .add_minute_cleanup_closure(|| panic!("deliberate panic in test cleanup closure"));
        let cleanup_run_count = Arc::clone(&non_panicking_cleanup_run_count);
        cleanup_closures_under_test.add_minute_cleanup_closure(move || {
            cleanup_run_count.fetch_add(1, Ordering::SeqCst);
        });

        cleanup_closures_under_test.run_all_cleanup_functions();
        cleanup_closures_under_test.run_all_cleanup_functions();

        assert_eq!(non_panicking_cleanup_run_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn accepted_connections_have_nagle_disabled() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let mut listener = tuned_listener(listener);

        let (accepted, client) = tokio::join!(listener.accept(), TcpStream::connect(addr));
        let (io, _peer) = accepted;
        let _client = client.expect("connect");

        assert!(io.nodelay().expect("read nodelay"));
    }

    #[tokio::test]
    async fn one_address_cannot_hold_more_proto_connections_than_allowed() {
        use super::{ClientIpKey, PerIpLimiter, acquire_worker_websocket_connection_slot};
        use axum::{Router, middleware};
        use std::net::{IpAddr, Ipv4Addr};
        use std::sync::Arc;

        let limiter = Arc::new(PerIpLimiter::new(1));
        let key = ClientIpKey {
            trusted_proxies: Arc::from([]),
        };
        let app = Router::new()
            .fallback(|| async { "ok" })
            .layer(middleware::from_fn_with_state(
                (key, Arc::clone(&limiter)),
                acquire_worker_websocket_connection_slot,
            ));
        let server = axum_test::TestServer::new(app);

        let held = limiter
            .try_acquire(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
            .expect("first slot");
        server
            .get("/proto")
            .await
            .assert_status(http::StatusCode::SERVICE_UNAVAILABLE);
        drop(held);
        server.get("/proto").await.assert_status_ok();
    }
}
