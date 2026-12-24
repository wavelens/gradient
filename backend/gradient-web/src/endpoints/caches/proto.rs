/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::extractors::Path;
use axum::extract::{Extension, State};
use axum::http::Method;
use axum::response::Response;
use std::net::IpAddr;
use std::sync::Arc;

use super::refusal::{CacheRefusal, ensure_cache_enabled};
use crate::access::{CacheAccess, Caller, load_cache};
use crate::authorization::{
    ApiKeyContext, MaybeApiKey, MaybeUser, WebSocketUpgradeCredentialRecheckRequestExtractor,
};
use crate::client_ip::ClientIp;
use crate::error::{WebError, WebResult};
use gradient_core::ServerState;
use gradient_db::DbContext;
use gradient_types::MCache;
use gradient_util::net::rate_limit_key_for_client_ip;
use gradient_wire::session::frame::SAFE_INFLIGHT_MESSAGE_SIZE;
use gradient_wire::{PerIpLimiter, ProtoLimiter};
use tokio::sync::OwnedSemaphorePermit;

pub struct ProtoConnectionLimits {
    all_sessions: Arc<ProtoLimiter>,
    cache_sessions: ProtoLimiter,
    anonymous_per_address: PerIpLimiter,
}

impl ProtoConnectionLimits {
    pub fn new(all_sessions: Arc<ProtoLimiter>, max_anonymous_per_address: usize) -> Self {
        Self {
            cache_sessions: ProtoLimiter::new((all_sessions.capacity() / 2).max(1)),
            anonymous_per_address: PerIpLimiter::new(max_anonymous_per_address),
            all_sessions,
        }
    }

    fn try_acquire(
        &self,
        anonymous: bool,
        client_ip: IpAddr,
    ) -> Result<Vec<OwnedSemaphorePermit>, CacheRefusal> {
        let mut permits = Vec::with_capacity(3);
        if anonymous {
            let address = rate_limit_key_for_client_ip(client_ip);
            permits.push(
                self.anonymous_per_address
                    .try_acquire(address)
                    .ok_or(CacheRefusal::TooManyConnectionsFromIp)?,
            );
        }
        for limiter in [&self.cache_sessions, &*self.all_sessions] {
            permits.push(
                limiter
                    .try_acquire()
                    .ok_or(CacheRefusal::ConnectionCapacityReached)?,
            );
        }
        Ok(permits)
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "arg-heavy; refactor tracked in #503"
)]
#[utoipa::path(
    get,
    path = "/cache/{cache}/proto",
    operation_id = "cacheProtoWebSocket",
    tag = "nix-cache",
    summary = "Cache proto WebSocket",
    description = "Read-only, cache-scoped WebSocket with the `/proto` wire format. Accepts only `CacheQuery` (Normal and Pull) and `NarRequest`. Public caches allow anonymous sessions (`GRADIENT_PROTO_ANONYMOUS_CACHE_ENABLE`), capped per address (IPv6 grouped by /64) by `GRADIENT_PROTO_ANONYMOUS_CACHE_MAX_CONNECTIONS_PER_IP`. All sessions on this route can use at most half of `GRADIENT_PROTO_MAX_CONNECTIONS`. Anonymous sessions also count toward the general anonymous WebSocket limit per address (``GRADIENT_HTTP_ANONYMOUS_WEBSOCKET_MAX_CONNECTIONS_PER_IP``, IPv6 grouped by /64). Private caches need `Authorization: Bearer GRAD<key>`.",
    params(("cache" = String, Path)),
    responses((status = SWITCHING_PROTOCOLS, description = "Switching Protocols - WebSocket upgrade successful"), WebError)
)]
pub async fn cache_proto(
    State(state): State<Arc<ServerState>>,
    Extension(MaybeUser(maybe_user)): Extension<MaybeUser>,
    Extension(api_key): Extension<MaybeApiKey>,
    Extension(limits): Extension<Arc<ProtoConnectionLimits>>,
    Extension(ClientIp(client_ip)): Extension<ClientIp>,
    Path(cache): Path<String>,
    credentials: WebSocketUpgradeCredentialRecheckRequestExtractor,
) -> WebResult<Response> {
    let anonymous = maybe_user.is_none() && api_key.as_ref().is_none();
    if anonymous && !state.config.proto.anonymous_cache_enable {
        return Err(CacheRefusal::AnonymousAccessDisabled.into());
    }
    let permits = limits.try_acquire(anonymous, client_ip)?;

    let db = state.db();
    let cache_id = load_cache_for_downloading_and_refuse_if_disabled(
        &db,
        Caller::from_user_and_api_key(&maybe_user, api_key.as_ref()),
        api_key.as_ref(),
        cache.clone(),
    )
    .await?
    .id;
    let guard = credentials.watch_caller_access_with_recheck(Method::GET, move |user, api_key| {
        let (db, cache) = (db.clone(), cache.clone());
        async move {
            load_cache_for_downloading_and_refuse_if_disabled(
                &db,
                Caller::from_user_and_api_key(&user, api_key.as_ref()),
                api_key.as_ref(),
                cache,
            )
            .await
            .map(drop)
        }
    });

    let shutdown = state.shutdown.clone();
    let handles = gradient_proto::handler::SessionHandles::from_state(&state);
    Ok(guard
        .set_max_message_and_frame_size_in_bytes(SAFE_INFLIGHT_MESSAGE_SIZE)
        .on_upgrade(move |sock, guard| async move {
            let _ = shutdown
                .spawn(async move {
                    let _permits = permits;
                    tokio::select! {
                        _ = gradient_proto::handler::handle_cache_socket(
                            gradient_wire::server::accept_axum(sock),
                            handles,
                            cache_id,
                        ) => {}
                        _ = guard.wait_until_access_lost() => {}
                    }
                })
                .await;
        }))
}

async fn load_cache_for_downloading_and_refuse_if_disabled(
    db: &DbContext,
    caller: Caller<'_>,
    api_key: Option<&ApiKeyContext>,
    cache: String,
) -> WebResult<MCache> {
    load_cache(db, caller, api_key, cache, CacheAccess::ReadStoreAllowed)
        .await
        .and_then(ensure_cache_enabled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use gradient_fixtures::mock::mock_db;
    use gradient_test_support::state::TestState;

    #[tokio::test]
    async fn open_session_access_check_fails_once_the_cache_is_turned_off() {
        let public_cache = MCache {
            public: true,
            ..gradient_fixtures::rows::cache()
        };
        let turned_off_cache = MCache {
            active: false,
            ..public_cache.clone()
        };
        let db = TestState::new()
            .web_db(
                mock_db()
                    .append_query_results([vec![public_cache.clone()]])
                    .append_query_results([vec![turned_off_cache]])
                    .into_connection(),
            )
            .build()
            .db();

        load_cache_for_downloading_and_refuse_if_disabled(
            &db,
            Caller::Anon,
            None,
            public_cache.name.clone(),
        )
        .await
        .expect("The active public cache is still readable.");
        let refusal = load_cache_for_downloading_and_refuse_if_disabled(
            &db,
            Caller::Anon,
            None,
            public_cache.name,
        )
        .await
        .expect_err("Disabled caches fail the recheck");
        assert_eq!(refusal.into_response().status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn cache_sessions_leave_half_of_the_connections_to_workers() {
        let all_sessions = Arc::new(ProtoLimiter::new(4));
        let limits = ProtoConnectionLimits::new(Arc::clone(&all_sessions), 32);
        let address: IpAddr = "203.0.113.9".parse().unwrap();

        let _first = limits.try_acquire(false, address).unwrap();
        let _second = limits.try_acquire(false, address).unwrap();

        assert!(matches!(
            limits.try_acquire(false, address),
            Err(CacheRefusal::ConnectionCapacityReached)
        ));
        assert_eq!(all_sessions.in_use(), 2);
    }

    #[test]
    fn anonymous_sessions_of_one_ipv6_network_share_a_limit() {
        let limits = ProtoConnectionLimits::new(Arc::new(ProtoLimiter::new(8)), 1);
        let address = |text: &str| text.parse::<IpAddr>().unwrap();

        let _held = limits
            .try_acquire(true, address("2001:db8:1:2::1"))
            .unwrap();

        assert!(matches!(
            limits.try_acquire(true, address("2001:db8:1:2:ffff::9")),
            Err(CacheRefusal::TooManyConnectionsFromIp)
        ));
        assert!(limits.try_acquire(true, address("2001:db8:1:3::1")).is_ok());
        assert!(
            limits
                .try_acquire(false, address("2001:db8:1:2::1"))
                .is_ok()
        );
    }
}
