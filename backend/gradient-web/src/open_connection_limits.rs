/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::authorization::RateLimitBucketOwner;
use crate::client_ip::ClientIp;
use crate::error::WebError;
use crate::refusal::{Refusal, RefusalStatus};
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use gradient_types::HttpArgs;
use gradient_util::net::rate_limit_key_for_client_ip;
use gradient_util::per_key_open_slot_limit::OpenSlotLimitPerKey;
use std::net::IpAddr;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub struct OpenConnectionLimits {
    accounts: OpenSlotLimitPerKey<RateLimitBucketOwner>,
    visitor_networks: OpenSlotLimitPerKey<IpAddr>,
    all_visitors: Arc<Semaphore>,
}

impl OpenConnectionLimits {
    pub fn from_config(http: &HttpArgs) -> Self {
        Self::new(
            http.max_open_connections_per_account.get(),
            http.anonymous_websocket_max_connections_per_ip.get(),
            http.anonymous_total_connection_limit.get(),
        )
    }

    pub(crate) fn new(per_account: usize, per_visitor_network: usize, all_visitors: usize) -> Self {
        Self {
            accounts: OpenSlotLimitPerKey::new(per_account),
            visitor_networks: OpenSlotLimitPerKey::new(per_visitor_network),
            all_visitors: Arc::new(Semaphore::new(all_visitors.min(Semaphore::MAX_PERMITS))),
        }
    }

    fn take_slot(
        &self,
        caller: Option<RateLimitBucketOwner>,
        client_ip: IpAddr,
    ) -> Result<ConnectionSlot, ConnectionLimitRefusal> {
        if let Some(account) = caller {
            return self
                .accounts
                .try_acquire_open_slot_for_key(account)
                .map(|account| ConnectionSlot {
                    _permits: vec![account],
                })
                .ok_or(ConnectionLimitRefusal::Account);
        }
        let network = self
            .visitor_networks
            .try_acquire_open_slot_for_key(rate_limit_key_for_client_ip(client_ip))
            .ok_or(ConnectionLimitRefusal::NetworkAddress)?;
        let total = Arc::clone(&self.all_visitors)
            .try_acquire_owned()
            .map_err(|_| ConnectionLimitRefusal::AllVisitors)?;
        Ok(ConnectionSlot {
            _permits: vec![network, total],
        })
    }
}

#[derive(Debug)]
pub struct ConnectionSlot {
    _permits: Vec<OwnedSemaphorePermit>,
}

impl<S: Send + Sync> FromRequestParts<S> for ConnectionSlot {
    type Rejection = WebError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let extensions = &parts.extensions;
        let ClientIp(client_ip) = *extensions
            .get::<ClientIp>()
            .ok_or_else(|| anyhow::anyhow!("client IP missing on a live connection route"))?;
        let limits = extensions
            .get::<Arc<OpenConnectionLimits>>()
            .ok_or_else(|| anyhow::anyhow!("open connection limits missing on this route"))?;
        Ok(limits.take_slot(
            RateLimitBucketOwner::from_request_extensions(extensions),
            client_ip,
        )?)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConnectionLimitRefusal {
    #[error(
        "This account or API key has too many live connections. Close some pages with live updates, then try again."
    )]
    Account,
    #[error(
        "Too many live connections from this network address. Close the pages with live updates or sign in, then try again."
    )]
    NetworkAddress,
    #[error(
        "Visitors without an account occupy all the live connections available on this server. Sign in or try again later."
    )]
    AllVisitors,
}

impl Refusal for ConnectionLimitRefusal {
    fn status(&self) -> RefusalStatus {
        RefusalStatus::TooManyRequests
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_types::{ApiId, UserId};

    fn address(last: u8) -> IpAddr {
        IpAddr::from([192, 0, 2, last])
    }

    #[test]
    fn accounts_and_visitors_have_separate_limits() {
        let limits = OpenConnectionLimits::new(2, 1, 10);
        let user = Some(RateLimitBucketOwner::User(UserId::now_v7()));
        let other_user = Some(RateLimitBucketOwner::User(UserId::now_v7()));
        let key = Some(RateLimitBucketOwner::ApiKey(ApiId::now_v7()));

        let _visitor = limits.take_slot(None, address(1)).expect("first visitor");
        assert_eq!(
            limits.take_slot(None, address(1)).unwrap_err(),
            ConnectionLimitRefusal::NetworkAddress
        );
        let _first = limits.take_slot(user, address(1)).expect("first of user");
        let second = limits.take_slot(user, address(2)).expect("second of user");
        assert_eq!(
            limits.take_slot(user, address(3)).unwrap_err(),
            ConnectionLimitRefusal::Account
        );
        let _other = limits
            .take_slot(other_user, address(1))
            .expect("other user");
        let _key = limits.take_slot(key, address(1)).expect("project key");
        drop(second);
        let _again = limits
            .take_slot(user, address(1))
            .expect("the closed connection frees its place");
    }

    #[test]
    fn total_limit_of_visitors_leaves_accounts_alone() {
        let limits = OpenConnectionLimits::new(1, 5, 2);
        let open = [address(1), address(2)].map(|ip| limits.take_slot(None, ip).expect("visitor"));

        assert_eq!(
            limits.take_slot(None, address(3)).unwrap_err(),
            ConnectionLimitRefusal::AllVisitors
        );
        let _user = limits
            .take_slot(
                Some(RateLimitBucketOwner::User(UserId::now_v7())),
                address(3),
            )
            .expect("accounts do not count as visitors");
        drop(open);
        let _visitor = limits
            .take_slot(None, address(3))
            .expect("closed connections free their places");
    }
}
