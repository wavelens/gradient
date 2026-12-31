/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::per_key_open_slot_limit::OpenSlotLimitPerKey;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, timeout, timeout_at};
use uuid::Uuid;

pub const UPLOAD_TURN_TIMEOUT: Duration = Duration::from_secs(600);
const UPLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MIN_UPLOAD_SPEED_AFTER_FIRST_MINUTE_WHILE_OTHER_UPLOAD_WAITS: u64 = 16 * 1024;

/// One uploader can use at most half of the reads. Its other requests wait outside the shared
/// queue, so requests of other uploaders start soon.
#[derive(Debug)]
pub struct UploadBodyReadLimit {
    per_uploader: OpenSlotLimitPerKey<Uuid>,
    all_uploaders: Arc<Semaphore>,
    waiting_uploads: Arc<()>,
}

#[derive(Debug)]
pub struct UploadReadGuard {
    _per_uploader: OwnedSemaphorePermit,
    _all_uploaders: OwnedSemaphorePermit,
    waiting_uploads: Weak<()>,
    started: Instant,
    received: u64,
}

impl UploadReadGuard {
    /// Uploads that send nothing for 1 minute get `None`. Uploads with an average below 16 KiB per
    /// second get `None` while other uploads wait for a free slot.
    pub async fn read_within_limits<T>(&self, read: impl Future<Output = T>) -> Option<T> {
        let mut deadline = Instant::now() + UPLOAD_IDLE_TIMEOUT;
        if self.waiting_uploads.strong_count() > 1 {
            let expected = Duration::from_secs(
                self.received / MIN_UPLOAD_SPEED_AFTER_FIRST_MINUTE_WHILE_OTHER_UPLOAD_WAITS,
            );
            deadline = deadline.min(self.started + UPLOAD_IDLE_TIMEOUT + expected);
        }
        timeout_at(deadline, read).await.ok()
    }

    pub fn add_received(&mut self, bytes: usize) {
        self.received += bytes as u64;
    }
}

impl UploadBodyReadLimit {
    pub fn new(max_reads: usize) -> Self {
        Self {
            per_uploader: OpenSlotLimitPerKey::new((max_reads / 2).max(1)),
            all_uploaders: Arc::new(Semaphore::new(max_reads)),
            waiting_uploads: Arc::new(()),
        }
    }

    pub async fn wait_for_upload_body_read(
        &self,
        uploader: Uuid,
        wait: Duration,
    ) -> Option<UploadReadGuard> {
        timeout(wait, async {
            let per_uploader = self
                .per_uploader
                .acquire_open_slot_for_key(uploader)
                .await
                .ok()?;
            let all_uploaders = match Arc::clone(&self.all_uploaders).try_acquire_owned() {
                Ok(free) => free,
                Err(_) => {
                    let _waiting = Arc::clone(&self.waiting_uploads);
                    Arc::clone(&self.all_uploaders).acquire_owned().await.ok()?
                }
            };
            Some(UploadReadGuard {
                _per_uploader: per_uploader,
                _all_uploaders: all_uploaders,
                waiting_uploads: Arc::downgrade(&self.waiting_uploads),
                started: Instant::now(),
                received: 0,
            })
        })
        .await
        .ok()?
    }

    pub fn remaining_reads(&self) -> usize {
        self.all_uploaders.available_permits()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::future::{FutureExt as _, join_all};
    use std::pin::pin;

    const NO_WAIT: Duration = Duration::ZERO;
    const MINUTE: Duration = Duration::from_secs(60);

    #[tokio::test(start_paused = true)]
    async fn an_uploader_with_many_requests_leaves_reads_for_others() {
        let limit = UploadBodyReadLimit::new(4);
        let [busy, other] = [Uuid::from_u128(1), Uuid::from_u128(2)];

        let held = join_all((0..8).map(|_| limit.wait_for_upload_body_read(busy, NO_WAIT))).await;

        assert_eq!(held.iter().flatten().count(), 2);
        assert!(
            limit
                .wait_for_upload_body_read(other, NO_WAIT)
                .await
                .is_some()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn many_waiting_requests_of_one_uploader_do_not_delay_the_next_read_of_another() {
        let limit = UploadBodyReadLimit::new(2);
        let [busy, holder, other] = [1, 2, 3].map(Uuid::from_u128);
        let first = limit
            .wait_for_upload_body_read(busy, NO_WAIT)
            .await
            .unwrap();
        let second = limit
            .wait_for_upload_body_read(holder, NO_WAIT)
            .await
            .unwrap();
        let waiting = join_all((0..50).map(|_| limit.wait_for_upload_body_read(busy, MINUTE)));
        let mut waiting = pin!(waiting);
        assert!(waiting.as_mut().now_or_never().is_none());

        drop(second);

        assert!(
            limit
                .wait_for_upload_body_read(other, NO_WAIT)
                .await
                .is_some()
        );
        drop(first);
    }

    async fn receive_1_kib_per_second(guard: &mut UploadReadGuard, time: Duration) -> bool {
        let started = Instant::now();
        while started.elapsed() < time {
            let next = tokio::time::sleep(Duration::from_secs(1)).map(|()| 1024);
            match guard.read_within_limits(next).await {
                Some(bytes) => guard.add_received(bytes),
                None => return false,
            }
        }
        true
    }

    #[tokio::test(start_paused = true)]
    async fn many_slow_uploads_of_one_uploader_continue_while_only_its_own_uploads_wait() {
        let limit = UploadBodyReadLimit::new(4);
        let uploader = Uuid::nil();
        let held = join_all((0..2).map(|_| limit.wait_for_upload_body_read(uploader, NO_WAIT)));
        let own_next = limit.wait_for_upload_body_read(uploader, MINUTE * 60);
        let slow = async {
            let held = held.await.into_iter().flatten();
            join_all(
                held.map(async |mut guard| receive_1_kib_per_second(&mut guard, MINUTE * 30).await),
            )
            .await
        };

        let (finished, own_next) = tokio::join!(slow, own_next);

        assert_eq!(finished, [true, true]);
        assert!(own_next.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_upload_ends_only_when_the_upload_of_another_uploader_waits_for_its_place() {
        let limit = UploadBodyReadLimit::new(1);
        let [slow, other] = [1, 2].map(Uuid::from_u128);
        let mut held = limit
            .wait_for_upload_body_read(slow, NO_WAIT)
            .await
            .unwrap();
        assert!(receive_1_kib_per_second(&mut held, MINUTE * 30).await);
        let started = Instant::now();

        let (next, stays) = tokio::join!(limit.wait_for_upload_body_read(other, MINUTE), async {
            let stays = receive_1_kib_per_second(&mut held, MINUTE * 30).await;
            drop(held);
            stays
        });

        assert!(!stays);
        assert!(next.is_some());
        assert!(started.elapsed() <= Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn an_upload_without_data_ends_after_a_minute() {
        let limit = UploadBodyReadLimit::new(1);
        let guard = limit.wait_for_upload_body_read(Uuid::nil(), NO_WAIT).await;
        let started = Instant::now();

        let read = guard
            .unwrap()
            .read_within_limits(std::future::pending::<()>())
            .await;

        assert!(read.is_none());
        assert_eq!(started.elapsed(), MINUTE);
        assert_eq!(limit.remaining_reads(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_request_starts_when_a_read_ends_and_gives_up_after_its_wait() {
        let limit = UploadBodyReadLimit::new(2);
        let uploader = Uuid::nil();
        let held = limit.wait_for_upload_body_read(uploader, NO_WAIT).await;
        let started = Instant::now();

        assert!(
            limit
                .wait_for_upload_body_read(uploader, MINUTE)
                .await
                .is_none()
        );
        assert_eq!(started.elapsed(), MINUTE);

        let (next, ()) = tokio::join!(limit.wait_for_upload_body_read(uploader, MINUTE), async {
            tokio::time::sleep(MINUTE / 2).await;
            drop(held);
        });
        assert!(next.is_some());
        drop(next);
        assert_eq!(limit.remaining_reads(), 2);
    }
}
