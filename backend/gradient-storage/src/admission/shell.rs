/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use gradient_util::sync::Mutex;
use gradient_wire::messages::is_small_upload;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use super::core::{AdmissionCore, Limits, ObjectKey, Request, SessionId};
use super::early_uploads::{UnrecordedUploadTotals, UploadReservation};

pub struct Admitted {
    pub id: u64,
    pub object: ObjectKey,
    pub permit: UploadPermit,
}

#[derive(Debug, Default)]
pub struct AdmissionStats {
    pub in_flight: usize,
    pub bytes_in_flight: u64,
    pub queued: Vec<(String, usize)>,
    pub granted_total: u64,
    pub wait_seconds_total: f64,
}

struct QueuedUpload {
    enqueued_at: Instant,
    grant_sender: mpsc::UnboundedSender<Admitted>,
}

pub struct UploadAdmission {
    core: Mutex<AdmissionCore>,
    early_uploads: Arc<UnrecordedUploadTotals>,
    sessions: Mutex<HashMap<SessionId, String>>,
    open_sessions_by_uploader: Mutex<HashMap<String, Weak<AdmissionSession>>>,
    queue_entries: Mutex<HashMap<(SessionId, u64), QueuedUpload>>,
    next_session: AtomicU64,
    next_upload_id: AtomicU64,
    granted_total: AtomicU64,
    wait_micros_total: AtomicU64,
    verification_slots: Arc<Semaphore>,
    hashing_slots: Arc<Semaphore>,
}

impl std::fmt::Debug for UploadAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UploadAdmission")
            .field("in_flight", &self.in_flight())
            .field("bytes_in_flight", &self.bytes_in_flight())
            .finish()
    }
}

impl UploadAdmission {
    pub fn new(limits: Limits) -> Arc<Self> {
        let slots = limits.concurrency.max(1);
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        Arc::new(Self {
            core: Mutex::new(AdmissionCore::new(limits)),
            early_uploads: UnrecordedUploadTotals::new(limits.bytes),
            sessions: Mutex::new(HashMap::new()),
            open_sessions_by_uploader: Mutex::new(HashMap::new()),
            queue_entries: Mutex::new(HashMap::new()),
            next_session: AtomicU64::new(1),
            next_upload_id: AtomicU64::new(1),
            granted_total: AtomicU64::new(0),
            wait_micros_total: AtomicU64::new(0),
            verification_slots: Arc::new(Semaphore::new(slots)),
            hashing_slots: Arc::new(Semaphore::new(slots.min(cores))),
        })
    }

    pub fn open_session(
        self: &Arc<Self>,
        label: &str,
    ) -> (AdmissionSession, mpsc::UnboundedReceiver<Admitted>) {
        let id = self.next_session.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        self.sessions.lock().insert(id, label.to_owned());
        (
            AdmissionSession {
                admission: Arc::clone(self),
                id,
                grant_sender: tx,
            },
            rx,
        )
    }

    fn session_for_uploader(
        self: &Arc<Self>,
        label: &str,
        uploader: &str,
    ) -> Arc<AdmissionSession> {
        let mut open = self.open_sessions_by_uploader.lock();
        let uploader = format!("{label}/{uploader}");
        if let Some(session) = open.get(&uploader).and_then(Weak::upgrade) {
            return session;
        }
        open.retain(|_, session| session.strong_count() > 0);
        let session = Arc::new(self.open_session(label).0);
        open.insert(uploader, Arc::downgrade(&session));
        session
    }

    pub fn in_flight(&self) -> usize {
        self.core.lock().in_flight()
    }

    pub fn bytes_in_flight(&self) -> u64 {
        self.core.lock().bytes_in_flight()
    }

    pub fn stats(&self) -> AdmissionStats {
        let (in_flight, bytes_in_flight, by_session) = {
            let core = self.core.lock();
            (
                core.in_flight(),
                core.bytes_in_flight(),
                core.queued_by_session(),
            )
        };
        let sessions = self.sessions.lock();
        let mut queued: HashMap<String, usize> = HashMap::new();
        for (session, n) in by_session {
            if let Some(label) = sessions.get(&session) {
                *queued.entry(label.clone()).or_default() += n;
            }
        }
        AdmissionStats {
            in_flight,
            bytes_in_flight,
            queued: queued.into_iter().collect(),
            granted_total: self.granted_total.load(Ordering::Relaxed),
            wait_seconds_total: self.wait_micros_total.load(Ordering::Relaxed) as f64 / 1e6,
        }
    }

    pub async fn admit(
        self: &Arc<Self>,
        label: &str,
        uploader: &str,
        object: ObjectKey,
        size: u64,
        wait: Duration,
    ) -> Option<HeldPermit> {
        let (grant_sender, mut admitted) = mpsc::unbounded_channel();
        let request = UploadRequest {
            session: self.session_for_uploader(label, uploader),
            id: self.next_upload_id.fetch_add(1, Ordering::Relaxed),
        };
        request.session.enqueue_upload(
            request.id,
            object,
            size,
            is_small_upload(size),
            grant_sender,
        );
        match tokio::time::timeout(wait, admitted.recv()).await {
            Ok(Some(Admitted { permit, .. })) => Some(HeldPermit {
                _permit: permit,
                _request: request,
            }),
            _ => None,
        }
    }

    fn apply(self: &Arc<Self>, change: impl FnOnce(&mut AdmissionCore) -> Vec<Request>) {
        let grants = change(&mut self.core.lock());
        for grant in grants {
            self.deliver(grant);
        }
    }

    fn deliver(self: &Arc<Self>, grant: Request) {
        let Request {
            session,
            id,
            object,
            priority,
            ..
        } = grant;
        self.granted_total.fetch_add(1, Ordering::Relaxed);
        let entry = self.queue_entries.lock().remove(&(session, id));
        let admitted = Admitted {
            id,
            object,
            permit: UploadPermit {
                admission: Arc::clone(self),
                session,
                id,
                priority,
            },
        };
        if let Some(QueuedUpload {
            enqueued_at,
            grant_sender,
        }) = entry
        {
            let waited = u64::try_from(enqueued_at.elapsed().as_micros()).unwrap_or(u64::MAX);
            self.wait_micros_total.fetch_add(waited, Ordering::Relaxed);
            let _ = grant_sender.send(admitted);
        }
    }
}

pub struct HeldPermit {
    _permit: UploadPermit,
    _request: UploadRequest,
}

struct UploadRequest {
    session: Arc<AdmissionSession>,
    id: u64,
}

impl Drop for UploadRequest {
    fn drop(&mut self) {
        self.session.cancel(self.id);
    }
}

pub struct AdmissionSession {
    admission: Arc<UploadAdmission>,
    id: SessionId,
    grant_sender: mpsc::UnboundedSender<Admitted>,
}

impl AdmissionSession {
    pub fn request(&self, id: u64, object: ObjectKey, size: u64, priority: bool) -> bool {
        self.enqueue_upload(id, object, size, priority, self.grant_sender.clone())
    }

    pub fn reserve_early_upload(&self, uploads: usize, bytes: u64) -> Option<UploadReservation> {
        self.admission
            .early_uploads
            .reserve_early_upload(self.id, uploads, bytes)
    }

    fn enqueue_upload(
        &self,
        id: u64,
        object: ObjectKey,
        size: u64,
        priority: bool,
        grant_sender: mpsc::UnboundedSender<Admitted>,
    ) -> bool {
        let session = self.id;
        let mut accepted = false;
        self.admission.apply(|core| {
            if core.contains_request(session, id) {
                return Vec::new();
            }
            accepted = true;
            self.admission.queue_entries.lock().insert(
                (session, id),
                QueuedUpload {
                    enqueued_at: Instant::now(),
                    grant_sender,
                },
            );
            core.enqueue(Request {
                session,
                id,
                object,
                size,
                priority,
            })
        });
        accepted
    }

    pub fn cancel(&self, id: u64) {
        let session = self.id;
        self.admission.queue_entries.lock().remove(&(session, id));
        self.admission.apply(|core| core.cancel(session, id));
    }
}

impl Drop for AdmissionSession {
    fn drop(&mut self) {
        self.admission.sessions.lock().remove(&self.id);
        let session = self.id;
        self.admission
            .queue_entries
            .lock()
            .retain(|(s, _), _| *s != session);
        self.admission.apply(|core| core.remove_session(session));
    }
}

/// Drops of `UploadPermit` end the upload on every exit path. Those drops return the budget and
/// grant the next upload of the same object.
pub struct UploadPermit {
    admission: Arc<UploadAdmission>,
    session: SessionId,
    id: u64,
    priority: bool,
}

impl UploadPermit {
    pub async fn release_slot_acquire_verify_permit(&self) -> Option<OwnedSemaphorePermit> {
        if self.priority {
            return None;
        }
        self.admission
            .apply(|core| core.release_transfer_slot(self.session, self.id));
        Arc::clone(&self.admission.verification_slots)
            .acquire_owned()
            .await
            .ok()
    }

    pub fn try_acquire_slot(&self) -> Option<OwnedSemaphorePermit> {
        if self.priority {
            return None;
        }
        Arc::clone(&self.admission.hashing_slots)
            .try_acquire_owned()
            .ok()
    }

    pub fn release_budget(&mut self) {
        let (session, id) = (self.session, self.id);
        self.admission
            .apply(|core| core.release_budget(session, id));
    }
}

impl Drop for UploadPermit {
    fn drop(&mut self) {
        let (session, id) = (self.session, self.id);
        self.admission.apply(|core| core.release(session, id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn nar(hash: &str) -> ObjectKey {
        ObjectKey::Nar(hash.into())
    }

    #[tokio::test]
    async fn uploads_above_the_limit_get_no_slot_for_a_check_during_receipt() {
        let a = UploadAdmission::new(Limits {
            concurrency: 1,
            bytes: u64::MAX,
        });
        let (session, mut rx) = a.open_session("w1");
        for (id, priority) in [(1, false), (2, false), (3, true)] {
            session.request(id, nar(&id.to_string()), 1, priority);
        }
        let mut permits = Vec::new();
        for _ in 0..2 {
            let permit = rx.recv().await.unwrap().permit;
            if !permit.priority {
                permit.release_slot_acquire_verify_permit().await;
            }
            permits.push(permit);
        }
        permits.push(rx.recv().await.unwrap().permit);
        permits.sort_by_key(|permit| permit.id);

        let slot = permits[0].try_acquire_slot();
        assert!(slot.is_some());
        assert!(permits[1].try_acquire_slot().is_none(), "the limit is 1");
        assert!(
            permits[1]
                .release_slot_acquire_verify_permit()
                .await
                .is_some()
        );
        drop(slot);
        assert!(permits[2].try_acquire_slot().is_none(), "a small upload");
        assert!(permits[1].try_acquire_slot().is_some());
    }

    fn admission(concurrency: usize) -> Arc<UploadAdmission> {
        UploadAdmission::new(Limits {
            concurrency,
            bytes: u64::MAX,
        })
    }

    async fn next(rx: &mut mpsc::UnboundedReceiver<Admitted>) -> Admitted {
        tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("no admission arrived")
            .expect("session channel closed")
    }

    fn idle(rx: &mut mpsc::UnboundedReceiver<Admitted>) -> bool {
        rx.try_recv().is_err()
    }

    #[tokio::test]
    async fn a_dropped_permit_grants_the_next_request() {
        let admission = admission(1);
        let (session, mut rx) = admission.open_session("test");
        session.request(1, nar("a"), 1, false);
        session.request(2, nar("b"), 1, false);
        let Admitted { id: 1, permit, .. } = next(&mut rx).await else {
            panic!("request 1 is granted first");
        };
        assert!(idle(&mut rx), "request 2 waits for the permit");
        drop(permit);
        assert!(matches!(next(&mut rx).await, Admitted { id: 2, .. }));
    }

    #[tokio::test]
    async fn received_uploads_are_verified_one_after_another_while_the_next_one_transfers() {
        let admission = admission(1);
        let (session, mut rx) = admission.open_session("test");
        for (id, hash) in ["a", "b", "c"].into_iter().enumerate() {
            session.request(id as u64, nar(hash), 1, false);
        }
        let first = next(&mut rx).await.permit;
        let verifying = first.release_slot_acquire_verify_permit().await;
        assert!(verifying.is_some());

        let second = next(&mut rx).await.permit;
        let mut waiting = std::pin::pin!(second.release_slot_acquire_verify_permit());
        assert!(futures::poll!(&mut waiting).is_pending());
        assert!(matches!(next(&mut rx).await, Admitted { id: 2, .. }));

        drop(verifying);
        assert!(waiting.await.is_some());
    }

    #[tokio::test]
    async fn a_small_upload_is_verified_beside_the_large_ones() {
        let admission = admission(1);
        let (session, mut rx) = admission.open_session("test");
        session.request(1, nar("a"), 1, false);
        session.request(2, nar("b"), 1, true);
        let large = next(&mut rx).await.permit;
        let small = next(&mut rx).await.permit;
        let _verifying = large.release_slot_acquire_verify_permit().await;
        let small_verification = small.release_slot_acquire_verify_permit();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), small_verification)
                .await
                .is_ok_and(|slot| slot.is_none())
        );
    }

    #[tokio::test]
    async fn upload_permit_is_granted_to_waiting_session_when_upload_ends() {
        let admission = admission(4);
        let (first, mut first_rx) = admission.open_session("test");
        let (second, mut second_rx) = admission.open_session("test");
        first.request(1, nar("a"), 1, false);
        second.request(9, nar("a"), 1, false);
        let Admitted { permit, .. } = next(&mut first_rx).await;
        assert!(idle(&mut second_rx));
        drop(permit);
        assert!(matches!(next(&mut second_rx).await, Admitted { id: 9, .. }));
    }

    #[tokio::test]
    async fn dropped_session_releases_permit_for_next_worker() {
        let admission = admission(1);
        let (first, mut first_rx) = admission.open_session("test");
        let (second, mut second_rx) = admission.open_session("test");
        first.request(1, nar("a"), 1, false);
        second.request(1, nar("b"), 1, false);
        let Admitted { permit, .. } = next(&mut first_rx).await;
        drop(first);
        assert!(idle(&mut second_rx), "the permit still holds the slot");
        drop(permit);
        let _held = next(&mut second_rx).await;
        assert_eq!(admission.in_flight(), 1);
    }

    #[tokio::test]
    async fn waiting_uploads_keep_byte_budget_across_reconnects_until_permits_drop() {
        let admission = UploadAdmission::new(Limits {
            concurrency: 10,
            bytes: 10,
        });
        let _verifying = admission.verification_slots.acquire_many(10).await;
        let mut waiting = Vec::new();
        for worker_session in 0..5 {
            let (session, mut rx) = admission.open_session("test");
            for id in 0..10 {
                let object = nar(&format!("{worker_session}-{id}"));
                session.request(id, object, 1, id % 2 == 0);
            }
            while let Ok(Admitted { permit, .. }) = rx.try_recv() {
                let mut received = Box::pin(async move {
                    let _slot = permit.release_slot_acquire_verify_permit().await;
                    std::future::pending::<()>().await;
                });
                assert!(futures::poll!(&mut received).is_pending());
                waiting.push(received);
            }
            drop(session);
        }

        assert_eq!((waiting.len(), admission.bytes_in_flight()), (10, 10));
        drop(waiting);
        assert_eq!((admission.in_flight(), admission.bytes_in_flight()), (0, 0));
    }

    #[tokio::test]
    async fn small_upload_is_admitted_when_all_regular_upload_slots_are_taken() {
        let admission = admission(1);
        let large = gradient_wire::messages::SMALL_UPLOAD_BYTES + 1;
        let _held = admission
            .admit("test", "a", nar("a"), large, Duration::from_secs(1))
            .await;
        assert!(
            admission
                .admit("test", "a", nar("b"), large, Duration::from_millis(50))
                .await
                .is_none()
        );
        assert!(
            admission
                .admit("test", "a", nar("c"), 1, Duration::from_millis(50))
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn many_parallel_uploads_of_one_uploader_leave_every_second_slot_to_a_worker() {
        let admission = admission(1);
        let (worker, mut worker_rx) = admission.open_session("worker");
        worker.request(0, nar("held"), 1, false);
        let Admitted { permit, .. } = next(&mut worker_rx).await;
        let mut uploads = futures::stream::FuturesUnordered::new();
        for upload in 0..20 {
            let admission = Arc::clone(&admission);
            uploads.push(async move {
                let large = gradient_wire::messages::SMALL_UPLOAD_BYTES + 1;
                let object = nar(&format!("cli{upload}"));
                admission
                    .admit("rest", "user", object, large, Duration::from_secs(5))
                    .await
            });
        }
        assert!(futures::poll!(futures::StreamExt::next(&mut uploads)).is_pending());
        worker.request(1, nar("first"), 1, false);
        worker.request(2, nar("second"), 1, false);

        drop(permit);
        for id in 1..=2 {
            let upload = futures::StreamExt::next(&mut uploads).await.flatten();
            assert!(idle(&mut worker_rx));
            drop(upload.expect("one upload of the user"));
            let Admitted {
                id: granted,
                permit,
                ..
            } = next(&mut worker_rx).await;
            assert_eq!(granted, id);
            drop(permit);
        }
    }

    #[tokio::test]
    async fn an_upload_that_gave_up_waiting_leaves_no_queue_entry() {
        let admission = admission(1);
        let large = gradient_wire::messages::SMALL_UPLOAD_BYTES + 1;
        let held = admission
            .admit("rest", "user", nar("a"), large, Duration::from_secs(1))
            .await
            .expect("the first upload");
        assert!(
            admission
                .admit("rest", "user", nar("b"), large, Duration::from_millis(20))
                .await
                .is_none()
        );
        drop(held);

        assert_eq!(admission.in_flight(), 0);
        assert!(admission.queue_entries.lock().is_empty());
        assert!(admission.sessions.lock().is_empty());
    }

    #[tokio::test]
    async fn cancelling_a_queued_request_never_grants_it() {
        let admission = admission(1);
        let (session, mut rx) = admission.open_session("test");
        session.request(1, nar("a"), 1, false);
        session.request(2, nar("b"), 1, false);
        let Admitted { permit, .. } = next(&mut rx).await;
        session.cancel(2);
        drop(permit);
        assert!(idle(&mut rx));
        assert_eq!(admission.in_flight(), 0);
    }

    #[tokio::test]
    async fn stats_report_queue_depth_per_label_and_count_grants() {
        let admission = admission(1);
        let (a, _a_rx) = admission.open_session("worker-a");
        let (b, _b_rx) = admission.open_session("worker-b");
        a.request(1, nar("x"), 1, false);
        b.request(1, nar("y"), 1, false);
        b.request(2, nar("z"), 1, false);
        let stats = admission.stats();
        assert_eq!(stats.in_flight, 1);
        assert_eq!(stats.granted_total, 1);
        assert!(stats.queued.contains(&("worker-b".to_owned(), 2)));
    }
}
