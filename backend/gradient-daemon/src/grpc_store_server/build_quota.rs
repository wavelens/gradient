/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

pub const ASSIGNED_BUILD_RESERVATION_TIMEOUT: Duration = Duration::from_secs(60);
const RESERVATION_CHECK_INTERVAL: Duration = Duration::from_secs(5);

type Reservations = HashMap<String, Vec<(Instant, OwnedSemaphorePermit)>>;

#[derive(Debug)]
pub struct BuildQuota {
    free_builds: Arc<Semaphore>,
    reserved: Mutex<Reservations>,
}

fn derivation_file_name(drv_path: &str) -> &str {
    drv_path.rsplit('/').next().unwrap_or(drv_path)
}

impl BuildQuota {
    pub fn new(max_builds: usize) -> Self {
        Self {
            free_builds: Arc::new(Semaphore::new(max_builds)),
            reserved: Mutex::default(),
        }
    }

    pub async fn reserve_build_slot(&self, drv_path: &str) {
        let permit = self.wait_for_build_permit().await;
        self.reservations()
            .entry(derivation_file_name(drv_path).to_owned())
            .or_default()
            .push((Instant::now(), permit));
    }

    pub async fn acquire_build_permit(&self, drv_path: &str) -> OwnedSemaphorePermit {
        match self.take_reserved_build_slot(drv_path) {
            Some(permit) => permit,
            None => self.wait_for_build_permit().await,
        }
    }

    pub fn release_reserved_build(&self, drv_path: &str) {
        drop(self.take_reserved_build_slot(drv_path));
    }

    async fn wait_for_build_permit(&self) -> OwnedSemaphorePermit {
        loop {
            self.remove_expired_reservations();
            let permit = Arc::clone(&self.free_builds).acquire_owned();
            if let Ok(Ok(permit)) = tokio::time::timeout(RESERVATION_CHECK_INTERVAL, permit).await {
                return permit;
            }
        }
    }

    fn take_reserved_build_slot(&self, drv_path: &str) -> Option<OwnedSemaphorePermit> {
        let mut reserved = self.reservations();
        let permits = reserved.get_mut(derivation_file_name(drv_path))?;
        let permit = permits.pop();
        if permits.is_empty() {
            reserved.remove(derivation_file_name(drv_path));
        }
        permit.map(|(_, permit)| permit)
    }

    fn remove_expired_reservations(&self) {
        self.reservations().retain(|_, permits| {
            permits.retain(|(reserved_at, _)| {
                reserved_at.elapsed() < ASSIGNED_BUILD_RESERVATION_TIMEOUT
            });
            !permits.is_empty()
        });
    }

    fn reservations(&self) -> MutexGuard<'_, Reservations> {
        self.reserved.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt as _;

    #[tokio::test]
    async fn build_of_reserved_derivation_uses_its_reservation() {
        let quota = BuildQuota::new(1);
        quota.reserve_build_slot("/nix/store/a.drv").await;
        assert!(quota.reserve_build_slot("b.drv").now_or_never().is_none());

        let build = quota.acquire_build_permit("a.drv").await;
        assert!(quota.reserve_build_slot("b.drv").now_or_never().is_none());

        drop(build);
        assert!(quota.reserve_build_slot("b.drv").now_or_never().is_some());
    }

    #[tokio::test]
    async fn cancelled_reservation_frees_its_slot() {
        let quota = BuildQuota::new(1);
        quota.reserve_build_slot("a.drv").await;
        quota.release_reserved_build("a.drv");
        assert!(quota.acquire_build_permit("b.drv").now_or_never().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn unused_reservation_expires() {
        let quota = BuildQuota::new(1);
        quota.reserve_build_slot("a.drv").await;
        let reserved_at = Instant::now();
        quota.reserve_build_slot("b.drv").await;
        assert!(reserved_at.elapsed() >= ASSIGNED_BUILD_RESERVATION_TIMEOUT);
    }
}
