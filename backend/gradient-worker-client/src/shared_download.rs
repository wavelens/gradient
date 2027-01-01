/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use gradient_util::sync::Mutex;
use tokio::sync::watch;

use crate::nar_recv::{NarPayload, WeakNarPayload};

const MIN_NO_DOWNLOAD_DURATION_MS: u64 = 250;

#[derive(Default)]
struct Slot {
    body: tokio::sync::Mutex<Option<WeakNarPayload>>,
    failure: Mutex<Failure>,
    running_jobs: DownloadCount,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum DownloadTiming {
    #[default]
    ForRunningJob,
    AdvanceLowPriority,
}

type DownloadCount = Arc<watch::Sender<usize>>;

pub struct RunningDownloadGuard(DownloadCount);

impl RunningDownloadGuard {
    fn new(count: &DownloadCount) -> Self {
        count.send_modify(|count| *count += 1);
        Self(Arc::clone(count))
    }
}

impl Drop for RunningDownloadGuard {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

/// Downloads for running jobs take priority. Downloads for later builds pause while active
/// downloads run, except when a running job and a later build share the same store path.
#[derive(Clone)]
pub struct LowPriorityDownload {
    running: watch::Receiver<usize>,
    waiting_for_path: watch::Receiver<usize>,
}

impl LowPriorityDownload {
    fn must_pause(&mut self) -> bool {
        let no_job_waits = *self.waiting_for_path.borrow_and_update() == 0;
        *self.running.borrow_and_update() > 0 && no_job_waits
    }

    async fn changed(&mut self) {
        tokio::select! {
            Ok(()) = self.running.changed() => {}
            Ok(()) = self.waiting_for_path.changed() => {}
            else => std::future::pending().await,
        }
    }

    pub async fn wait_for_running_download(&mut self) {
        while !self.must_pause() {
            self.changed().await;
        }
    }

    pub async fn wait_for_no_download(&mut self) {
        if !self.must_pause() {
            return;
        }
        loop {
            while self.must_pause() {
                self.changed().await;
            }
            if *self.waiting_for_path.borrow() > 0 {
                return;
            }
            let quiet = Duration::from_millis(MIN_NO_DOWNLOAD_DURATION_MS);
            if tokio::time::timeout(quiet, self.changed()).await.is_err() {
                return;
            }
        }
    }
}

#[derive(Default, Clone)]
struct Failure {
    count: u64,
    reason: String,
}

/// Jobs starting together miss the same inputs. Later jobs wait for the first transfer of a store
/// path and take a clone of its body. Jobs waiting on a failed transfer fail with it, and a
/// dropped transfer leaves the path to the next waiting job.
#[derive(Clone, Default)]
pub struct SharedDownloads {
    slots: Arc<Mutex<HashMap<String, Arc<Slot>>>>,
    running: DownloadCount,
}

impl SharedDownloads {
    fn slot(&self, store_path: &str) -> Arc<Slot> {
        let mut slots = self.slots.lock();
        slots.retain(|_, slot| {
            Arc::strong_count(slot) > 1
                || slot.body.try_lock().is_ok_and(|body| {
                    body.as_ref()
                        .is_some_and(|shared| shared.upgrade().is_some())
                })
        });
        Arc::clone(slots.entry(store_path.to_owned()).or_default())
    }

    pub async fn fetch<F, Fut>(&self, store_path: &str, download: F) -> Result<Option<NarPayload>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Option<NarPayload>>>,
    {
        let slot = self.slot(store_path);
        let _waiting = RunningDownloadGuard::new(&slot.running_jobs);
        let _running = self.start_download();
        let failures_before = slot.failure.lock().count;
        let mut body = slot.body.lock().await;
        if let Some(shared) = body.as_ref().and_then(WeakNarPayload::upgrade) {
            return Ok(Some(shared));
        }

        let failure = slot.failure.lock().clone();
        anyhow::ensure!(
            failure.count == failures_before,
            "the shared transfer of {store_path} failed: {}",
            failure.reason
        );

        let downloaded = download().await.inspect_err(|e| {
            let mut failure = slot.failure.lock();
            failure.count += 1;
            failure.reason = format!("{e:#}");
        })?;
        *body = downloaded.as_ref().map(NarPayload::downgrade);
        Ok(downloaded)
    }

    pub async fn fetch_for_later_build<F, Fut>(
        &self,
        store_path: &str,
        download: F,
    ) -> Result<Option<NarPayload>>
    where
        F: FnOnce(LowPriorityDownload) -> Fut,
        Fut: Future<Output = Result<Option<NarPayload>>>,
    {
        let slot = self.slot(store_path);
        let mut low_priority = LowPriorityDownload {
            running: self.running.subscribe(),
            waiting_for_path: slot.running_jobs.subscribe(),
        };
        low_priority.wait_for_no_download().await;
        let mut body = slot.body.lock().await;
        if let Some(shared) = body.as_ref().and_then(WeakNarPayload::upgrade) {
            return Ok(Some(shared));
        }
        let downloaded = download(low_priority).await?;
        *body = downloaded.as_ref().map(NarPayload::downgrade);
        Ok(downloaded)
    }

    pub async fn fetch_with_timing<F, Fut>(
        &self,
        timing: DownloadTiming,
        store_path: &str,
        download: F,
    ) -> Result<Option<NarPayload>>
    where
        F: FnOnce(Option<LowPriorityDownload>) -> Fut,
        Fut: Future<Output = Result<Option<NarPayload>>>,
    {
        match timing {
            DownloadTiming::ForRunningJob => self.fetch(store_path, || download(None)).await,
            DownloadTiming::AdvanceLowPriority => {
                self.fetch_for_later_build(store_path, |low_priority| download(Some(low_priority)))
                    .await
            }
        }
    }

    pub fn start_download(&self) -> RunningDownloadGuard {
        RunningDownloadGuard::new(&self.running)
    }

    pub fn create_early_batch(&self) -> LowPriorityDownload {
        LowPriorityDownload {
            running: self.running.subscribe(),
            waiting_for_path: watch::Sender::new(0).subscribe(),
        }
    }

    pub fn evict(&self, store_path: &str) {
        self.slots.lock().remove(store_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const PATH: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-hello";

    fn nar() -> Result<Option<NarPayload>> {
        Ok(Some(b"nar".to_vec().into()))
    }

    #[tokio::test]
    async fn jobs_fetching_the_same_path_together_download_it_once() {
        let downloads = SharedDownloads::default();
        let calls = AtomicUsize::new(0);
        let download = || async {
            calls.fetch_add(1, Ordering::Relaxed);
            tokio::task::yield_now().await;
            nar()
        };

        let (first, second) = tokio::join!(
            downloads.fetch(PATH, download),
            downloads.fetch(PATH, download)
        );

        assert_eq!(calls.load(Ordering::Relaxed), 1);
        for body in [first, second] {
            assert_eq!(body.unwrap().unwrap().into_bytes().await.unwrap(), b"nar");
        }
    }

    #[tokio::test]
    async fn jobs_waiting_on_a_failed_transfer_fail_with_it() {
        let downloads = SharedDownloads::default();
        let failing = || async {
            tokio::task::yield_now().await;
            anyhow::bail!("connection reset")
        };
        let waiting = || async { anyhow::bail!("a waiting job must not transfer again") };

        let (first, second) = tokio::join!(
            downloads.fetch(PATH, failing),
            downloads.fetch(PATH, waiting)
        );

        assert!(first.is_err());
        let shared = format!("{:#}", second.unwrap_err());
        assert!(shared.contains("connection reset"), "{shared}");
    }

    #[tokio::test]
    async fn a_failed_download_leaves_the_path_to_a_later_job() {
        let downloads = SharedDownloads::default();
        let failed = downloads
            .fetch(PATH, || async { anyhow::bail!("connection reset") })
            .await;
        assert!(failed.is_err());

        let retried = downloads.fetch(PATH, || async { nar() }).await;
        assert!(retried.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_path_is_downloaded_again_once_no_job_holds_its_body() {
        let downloads = SharedDownloads::default();
        let calls = AtomicUsize::new(0);
        let download = || async {
            calls.fetch_add(1, Ordering::Relaxed);
            nar()
        };

        drop(downloads.fetch(PATH, download).await.unwrap());
        drop(downloads.fetch(PATH, download).await.unwrap());

        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    async fn is_pending(future: impl Future) -> bool {
        let wait = Duration::from_millis(4 * MIN_NO_DOWNLOAD_DURATION_MS);
        tokio::time::timeout(wait, future).await.is_err()
    }

    #[tokio::test(start_paused = true)]
    async fn an_early_download_waits_for_downloads_of_running_jobs() {
        let downloads = SharedDownloads::default();
        let running = downloads.start_download();
        let early = downloads.fetch_for_later_build(PATH, |_| async { nar() });
        tokio::pin!(early);

        assert!(is_pending(&mut early).await);
        drop(running);
        assert!(!is_pending(&mut early).await);
    }

    #[tokio::test(start_paused = true)]
    async fn an_early_download_pauses_for_another_path_until_a_job_needs_its_own_path() {
        let downloads = SharedDownloads::default();
        let (chunk_sender, mut first_chunk) = tokio::sync::mpsc::channel(1);
        let early = downloads.fetch_for_later_build(PATH, async |mut low_priority| {
            chunk_sender.send(()).await?;
            low_priority.wait_for_running_download().await;
            low_priority.wait_for_no_download().await;
            nar()
        });
        tokio::pin!(early);
        assert!(is_pending(&mut early).await);
        first_chunk.recv().await.unwrap();

        let _other_path = downloads.start_download();
        assert!(is_pending(&mut early).await);

        let unexpected = || async { anyhow::bail!("the running transfer must be shared") };
        let job = downloads.fetch(PATH, unexpected);
        let (early, job) = tokio::join!(early, job);
        assert!(early.unwrap().is_some());
        assert!(job.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_job_downloads_a_path_itself_after_a_failed_or_canceled_early_download() {
        let downloads = SharedDownloads::default();
        let failing = downloads.fetch_for_later_build(PATH, |_| async {
            tokio::task::yield_now().await;
            anyhow::bail!("connection reset")
        });
        let (early, job) = tokio::join!(failing, downloads.fetch(PATH, || async { nar() }));
        assert!(early.is_err());
        assert!(job.unwrap().is_some());

        let canceled = tokio::time::timeout(
            Duration::from_millis(1),
            downloads.fetch_for_later_build(PATH, |_| std::future::pending()),
        );
        let (early, job) = tokio::join!(canceled, downloads.fetch(PATH, || async { nar() }));
        assert!(early.is_err());
        assert!(job.unwrap().is_some());
    }

    #[tokio::test]
    async fn an_evicted_body_is_downloaded_again() {
        let downloads = SharedDownloads::default();
        let calls = AtomicUsize::new(0);
        let download = || async {
            calls.fetch_add(1, Ordering::Relaxed);
            nar()
        };

        let corrupt = downloads.fetch(PATH, download).await.unwrap();
        downloads.evict(PATH);
        let fresh = downloads.fetch(PATH, download).await.unwrap();

        assert_eq!(calls.load(Ordering::Relaxed), 2);
        drop((corrupt, fresh));
    }
}
