/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::net::IpAddr;
use std::sync::Arc;

use tokio::sync::{AcquireError, OwnedSemaphorePermit, Semaphore};

use crate::net::rate_limit_key_for_client_ip;
use crate::per_key_open_slot_limit::OpenSlotLimitPerKey;

const MAX_OPEN_DOWNLOADS_PER_CLIENT: usize = 16;

#[derive(Debug)]
pub struct DownloadLimit {
    all_clients: Arc<Semaphore>,
    per_client: OpenSlotLimitPerKey<IpAddr>,
}

#[derive(Debug)]
pub struct DownloadPermitPair {
    _client: OwnedSemaphorePermit,
    _all_clients: OwnedSemaphorePermit,
}

impl DownloadLimit {
    pub fn new(max_open_downloads: usize) -> Self {
        Self {
            all_clients: Arc::new(Semaphore::new(max_open_downloads)),
            per_client: OpenSlotLimitPerKey::new(MAX_OPEN_DOWNLOADS_PER_CLIENT),
        }
    }

    pub async fn acquire(&self, client_ip: IpAddr) -> Result<DownloadPermitPair, AcquireError> {
        let client = self
            .per_client
            .acquire_open_slot_for_key(rate_limit_key_for_client_ip(client_ip))
            .await?;
        let all_clients = Arc::clone(&self.all_clients).acquire_owned().await?;
        Ok(DownloadPermitPair {
            _client: client,
            _all_clients: all_clients,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt as _;

    fn ip(address: &str) -> IpAddr {
        address.parse().unwrap()
    }

    #[tokio::test]
    async fn one_client_network_leaves_places_for_other_clients() {
        let limit = DownloadLimit::new(MAX_OPEN_DOWNLOADS_PER_CLIENT + 1);
        let mut open = Vec::new();
        for _ in 0..MAX_OPEN_DOWNLOADS_PER_CLIENT {
            open.push(limit.acquire(ip("2001:db8::1")).await.unwrap());
        }

        assert!(limit.acquire(ip("2001:db8::2")).now_or_never().is_none());
        let other = limit.acquire(ip("192.0.2.1")).now_or_never();
        assert!(matches!(other, Some(Ok(_))));

        open.pop();
        let next = limit.acquire(ip("2001:db8::2")).now_or_never();
        assert!(matches!(next, Some(Ok(_))));
    }

    #[tokio::test]
    async fn all_clients_together_stay_within_the_limit() {
        let limit = DownloadLimit::new(1);
        let first = limit.acquire(ip("192.0.2.1")).await.unwrap();

        assert!(limit.acquire(ip("192.0.2.2")).now_or_never().is_none());
        drop(first);
        assert!(limit.acquire(ip("192.0.2.2")).now_or_never().is_some());
    }
}
