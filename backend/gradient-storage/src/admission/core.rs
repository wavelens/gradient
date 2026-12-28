/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet, VecDeque};

use gradient_wire::messages::SMALL_UPLOADS_IN_FLIGHT;

const LARGE_UPLOADS_IN_FLIGHT_FACTOR: usize = 4;

pub type SessionId = u64;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ObjectKey {
    Nar(String),
    EvalCache(String),
    Rest(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub session: SessionId,
    pub id: u64,
    pub object: ObjectKey,
    pub size: u64,
    pub priority: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub concurrency: usize,
    pub bytes: u64,
}

/// Uploads are granted round-robin across sessions and FIFO within one. Priority requests are
/// getting their own window and no request is ever bypassing a blocked head. Only one upload per
/// object can proceed at a time. The next upload for that object can start after the current one
/// ended. Each producer can then upload its own bytes and get its own row.
pub struct AdmissionCore {
    limits: Limits,
    ring: VecDeque<SessionId>,
    queues: HashMap<SessionId, VecDeque<Request>>,
    granted: HashMap<(SessionId, u64), Request>,
    budget_returned: HashMap<(SessionId, u64), ObjectKey>,
    leaders: HashSet<ObjectKey>,
    followers: HashMap<ObjectKey, Vec<Request>>,
    bytes_in_flight: u128,
    small_in_flight: usize,
    large_in_flight: HashSet<(SessionId, u64)>,
}

impl AdmissionCore {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            ring: VecDeque::new(),
            queues: HashMap::new(),
            granted: HashMap::new(),
            budget_returned: HashMap::new(),
            leaders: HashSet::new(),
            followers: HashMap::new(),
            bytes_in_flight: 0,
            small_in_flight: 0,
            large_in_flight: HashSet::new(),
        }
    }

    pub fn in_flight(&self) -> usize {
        self.granted.len()
    }

    pub fn bytes_in_flight(&self) -> u64 {
        u64::try_from(self.bytes_in_flight).unwrap_or(u64::MAX)
    }

    pub fn queued(&self, session: SessionId) -> usize {
        self.queues.get(&session).map_or(0, VecDeque::len)
    }

    pub fn queued_by_session(&self) -> Vec<(SessionId, usize)> {
        self.queues.iter().map(|(s, q)| (*s, q.len())).collect()
    }

    pub fn contains_request(&self, session: SessionId, id: u64) -> bool {
        let key = (session, id);
        self.granted.contains_key(&key)
            || self.budget_returned.contains_key(&key)
            || self
                .queues
                .get(&session)
                .is_some_and(|queue| queue.iter().any(|r| r.id == id))
            || self
                .followers
                .values()
                .flatten()
                .any(|r| r.session == session && r.id == id)
    }

    pub fn enqueue(&mut self, request: Request) -> Vec<Request> {
        self.push_back(request);
        self.pump()
    }

    pub fn release(&mut self, session: SessionId, id: u64) -> Vec<Request> {
        self.finish(session, id);
        self.pump()
    }

    pub fn release_budget(&mut self, session: SessionId, id: u64) -> Vec<Request> {
        self.return_budget(session, id);
        self.pump()
    }

    pub fn release_transfer_slot(&mut self, session: SessionId, id: u64) -> Vec<Request> {
        self.large_in_flight.remove(&(session, id));
        self.pump()
    }

    pub fn cancel(&mut self, session: SessionId, id: u64) -> Vec<Request> {
        if let Some(queue) = self.queues.get_mut(&session) {
            queue.retain(|r| r.id != id);
        }
        for followers in self.followers.values_mut() {
            followers.retain(|r| !(r.session == session && r.id == id));
        }
        self.drop_empty(session);
        self.pump()
    }

    pub fn remove_session(&mut self, session: SessionId) -> Vec<Request> {
        self.queues.remove(&session);
        self.ring.retain(|s| *s != session);
        for followers in self.followers.values_mut() {
            followers.retain(|r| r.session != session);
        }
        self.pump()
    }

    fn return_budget(&mut self, session: SessionId, id: u64) {
        let Some(request) = self.granted.remove(&(session, id)) else {
            return;
        };

        self.bytes_in_flight -= u128::from(request.size);
        self.large_in_flight.remove(&(session, id));
        if request.priority {
            self.small_in_flight -= 1;
        }

        self.budget_returned.insert((session, id), request.object);
    }

    fn finish(&mut self, session: SessionId, id: u64) {
        self.return_budget(session, id);
        let Some(object) = self.budget_returned.remove(&(session, id)) else {
            return;
        };

        self.leaders.remove(&object);
        let followers = self.followers.remove(&object).unwrap_or_default();
        self.requeue_in_order(followers);
    }

    fn pump(&mut self) -> Vec<Request> {
        let mut grants = Vec::new();
        while let Some(head) = self.head() {
            if self.leaders.contains(&head.object) {
                self.pop_head();
                self.followers
                    .entry(head.object.clone())
                    .or_default()
                    .push(head);
                continue;
            }
            if !self.fits(&head) {
                break;
            }
            self.pop_head();
            if self.ring.front() == Some(&head.session) {
                self.ring.rotate_left(1);
            }
            self.bytes_in_flight += u128::from(head.size);
            if head.priority {
                self.small_in_flight += 1;
            } else {
                self.large_in_flight.insert((head.session, head.id));
            }
            self.leaders.insert(head.object.clone());
            self.granted.insert((head.session, head.id), head.clone());
            grants.push(head);
        }
        grants
    }

    fn head(&mut self) -> Option<Request> {
        if let Some(at) = self.ring.iter().position(|s| {
            self.queues
                .get(s)
                .and_then(VecDeque::front)
                .is_some_and(|r| r.priority)
        }) {
            self.ring.rotate_left(at);
        }
        let session = self.ring.front()?;
        self.queues.get(session)?.front().cloned()
    }

    fn pop_head(&mut self) {
        let Some(&session) = self.ring.front() else {
            return;
        };
        if let Some(queue) = self.queues.get_mut(&session) {
            queue.pop_front();
        }
        self.drop_empty(session);
    }

    fn fits(&self, request: &Request) -> bool {
        let (granted, transferring, window) = if request.priority {
            (
                self.small_in_flight,
                self.small_in_flight,
                SMALL_UPLOADS_IN_FLIGHT,
            )
        } else {
            (
                self.granted.len() - self.small_in_flight,
                self.large_in_flight.len(),
                self.limits.concurrency,
            )
        };
        granted == 0
            || (transferring < window
                && granted < window.saturating_mul(LARGE_UPLOADS_IN_FLIGHT_FACTOR)
                && self.bytes_in_flight + u128::from(request.size) <= u128::from(self.limits.bytes))
    }

    fn push_back(&mut self, request: Request) {
        let session = request.session;
        let queue = self.queues.entry(session).or_default();
        if queue.is_empty() {
            self.ring.push_back(session);
        }
        let at = if request.priority {
            queue
                .iter()
                .position(|r| !r.priority)
                .unwrap_or(queue.len())
        } else {
            queue.len()
        };
        queue.insert(at, request);
    }

    fn requeue_in_order(&mut self, followers: Vec<Request>) {
        for follower in followers.iter().rev() {
            self.queues
                .entry(follower.session)
                .or_default()
                .push_front(follower.clone());
        }
        for follower in &followers {
            if !self.ring.contains(&follower.session) {
                self.ring.push_back(follower.session);
            }
        }
    }

    fn drop_empty(&mut self, session: SessionId) {
        if self.queues.get(&session).is_some_and(VecDeque::is_empty) {
            self.queues.remove(&session);
            self.ring.retain(|s| *s != session);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn req(session: SessionId, id: u64, hash: &str, size: u64) -> Request {
        Request {
            session,
            id,
            object: ObjectKey::Nar(hash.into()),
            size,
            priority: false,
        }
    }

    fn small_req(session: SessionId, id: u64, hash: &str) -> Request {
        Request {
            priority: true,
            ..req(session, id, hash, 1)
        }
    }

    #[test]
    fn small_uploads_are_granted_beside_the_large_ones() {
        let mut core = core(1, GIB);
        assert_eq!(granted(&core.enqueue(req(1, 1, "a", 1))), vec![(1, 1)]);
        assert_eq!(granted(&core.enqueue(req(1, 2, "b", 1))), vec![]);
        assert_eq!(granted(&core.enqueue(small_req(2, 3, "c"))), vec![(2, 3)]);
        assert_eq!(granted(&core.enqueue(small_req(1, 4, "d"))), vec![(1, 4)]);
        assert_eq!(granted(&core.release(1, 1)), vec![(1, 2)]);
    }

    #[test]
    fn the_small_window_is_a_bound_of_its_own() {
        let mut core = core(1, GIB);
        for id in 0..SMALL_UPLOADS_IN_FLIGHT as u64 {
            assert_eq!(
                granted(&core.enqueue(small_req(1, id, &id.to_string()))),
                vec![(1, id)]
            );
        }
        let over = SMALL_UPLOADS_IN_FLIGHT as u64;
        assert_eq!(granted(&core.enqueue(small_req(1, over, "over"))), vec![]);
        assert_eq!(granted(&core.release(1, 0)), vec![(1, over)]);
    }

    #[test]
    fn a_priority_upload_is_granted_beside_an_ordinary_grant_of_u64_max() {
        let mut core = core(2, GIB);
        assert_eq!(
            granted(&core.enqueue(req(1, 1, "a", u64::MAX))),
            vec![(1, 1)]
        );
        assert_eq!(granted(&core.enqueue(small_req(2, 2, "b"))), vec![(2, 2)]);
        assert_eq!(core.bytes_in_flight(), u64::MAX);
    }

    #[test]
    fn a_one_byte_upload_is_queued_while_a_u64_max_upload_grant_is_active() {
        let mut core = core(2, GIB);
        assert_eq!(
            granted(&core.enqueue(req(1, 1, "a", u64::MAX))),
            vec![(1, 1)]
        );
        assert_eq!(granted(&core.enqueue(req(2, 2, "b", 1))), vec![]);
        assert_eq!(core.queued(2), 1);
        assert_eq!(granted(&core.release(1, 1)), vec![(2, 2)]);
    }

    #[test]
    fn in_flight_byte_count_returns_to_zero_after_max_and_one_byte_grants_and_next_request_is_granted()
     {
        let mut core = core(2, GIB);
        core.enqueue(req(1, 1, "a", u64::MAX));
        core.enqueue(small_req(2, 2, "b"));
        assert!(core.release(1, 1).is_empty());
        assert!(core.release(2, 2).is_empty());
        assert_eq!(core.bytes_in_flight(), 0);
        assert_eq!(granted(&core.enqueue(req(3, 3, "c", GIB))), vec![(3, 3)]);
    }

    fn granted(grants: &[Request]) -> Vec<(SessionId, u64)> {
        grants.iter().map(|r| (r.session, r.id)).collect()
    }

    fn core(concurrency: usize, bytes: u64) -> AdmissionCore {
        AdmissionCore::new(Limits { concurrency, bytes })
    }

    #[test]
    fn a_request_is_known_until_its_upload_ended() {
        let mut c = core(1, 10 * GIB);
        c.enqueue(req(1, 1, "a", 1));
        c.enqueue(req(1, 2, "b", 1));
        c.enqueue(req(2, 1, "a", 1));
        assert!(c.contains_request(1, 1) && c.contains_request(1, 2) && c.contains_request(2, 1));
        assert!(!c.contains_request(2, 2));

        c.release_budget(1, 1);
        assert!(c.contains_request(1, 1), "the upload is not recorded yet");
        c.release(1, 1);
        assert!(!c.contains_request(1, 1));
        c.cancel(2, 1);
        assert!(!c.contains_request(2, 1));
    }

    #[test]
    fn grants_up_to_the_concurrency_limit_and_queues_the_rest() {
        let mut c = core(2, 10 * GIB);
        assert_eq!(granted(&c.enqueue(req(1, 1, "a", 1))), vec![(1, 1)]);
        assert_eq!(granted(&c.enqueue(req(1, 2, "b", 1))), vec![(1, 2)]);
        assert!(c.enqueue(req(1, 3, "c", 1)).is_empty());
        assert_eq!(c.queued(1), 1);
        assert_eq!(granted(&c.release(1, 1)), vec![(1, 3)]);
    }

    #[test]
    fn freed_permits_rotate_across_sessions() {
        let mut c = core(1, 10 * GIB);
        c.enqueue(req(1, 1, "a", 1));
        c.enqueue(req(1, 2, "b", 1));
        c.enqueue(req(1, 3, "c", 1));
        c.enqueue(req(2, 1, "d", 1));
        assert_eq!(granted(&c.release(1, 1)), vec![(1, 2)]);
        assert_eq!(granted(&c.release(1, 2)), vec![(2, 1)]);
        assert_eq!(granted(&c.release(2, 1)), vec![(1, 3)]);
    }

    #[test]
    fn a_drained_session_keeps_the_ring_order_of_the_rest() {
        let mut c = core(1, 10 * GIB);
        c.enqueue(req(9, 1, "z", 1));
        c.enqueue(req(1, 1, "a", 1));
        c.enqueue(req(2, 1, "b", 1));
        c.enqueue(req(3, 1, "c", 1));
        assert_eq!(granted(&c.release(9, 1)), vec![(1, 1)]);
        assert_eq!(granted(&c.release(1, 1)), vec![(2, 1)]);
    }

    #[test]
    fn the_byte_budget_holds_back_a_request_that_does_not_fit() {
        let mut c = core(16, 10 * GIB);
        assert_eq!(granted(&c.enqueue(req(1, 1, "a", 6 * GIB))), vec![(1, 1)]);
        assert!(c.enqueue(req(2, 1, "b", 6 * GIB)).is_empty());
        assert_eq!(c.bytes_in_flight(), 6 * GIB);
        assert_eq!(granted(&c.release(1, 1)), vec![(2, 1)]);
    }

    #[test]
    fn nothing_bypasses_a_blocked_head() {
        let mut c = core(16, 10 * GIB);
        c.enqueue(req(1, 1, "a", 6 * GIB));
        assert!(c.enqueue(req(2, 1, "b", 6 * GIB)).is_empty());
        assert!(
            c.enqueue(req(3, 1, "c", 1)).is_empty(),
            "a small request must wait behind the blocked head"
        );
        assert_eq!(granted(&c.release(1, 1)), vec![(2, 1), (3, 1)]);
    }

    #[test]
    fn an_oversized_request_runs_alone_once_idle() {
        let mut c = core(16, 10 * GIB);
        c.enqueue(req(1, 1, "a", 1));
        assert!(c.enqueue(req(2, 1, "big", 20 * GIB)).is_empty());
        assert_eq!(granted(&c.release(1, 1)), vec![(2, 1)]);
        assert!(
            c.enqueue(req(3, 1, "c", 1)).is_empty(),
            "the oversized upload runs alone"
        );
        assert_eq!(granted(&c.release(2, 1)), vec![(3, 1)]);
    }

    #[test]
    fn second_upload_waits_for_first_upload_to_end() {
        let mut c = core(16, 10 * GIB);
        c.enqueue(req(1, 1, "a", 1));
        assert!(c.enqueue(req(2, 7, "a", 1)).is_empty());
        assert_eq!(c.in_flight(), 1, "a follower holds no permit");
        assert_eq!(granted(&c.release(1, 1)), vec![(2, 7)]);
    }

    #[test]
    fn a_follower_does_not_block_its_sessions_other_requests() {
        let mut c = core(16, 10 * GIB);
        c.enqueue(req(1, 1, "a", 1));
        c.enqueue(req(2, 1, "a", 1));
        assert_eq!(granted(&c.enqueue(req(2, 2, "b", 1))), vec![(2, 2)]);
    }

    #[test]
    fn waiting_upload_requests_for_same_object_are_granted_in_request_order() {
        let mut c = core(16, 10 * GIB);
        c.enqueue(req(1, 1, "a", 1));
        c.enqueue(req(2, 1, "a", 1));
        c.enqueue(req(3, 1, "a", 1));
        assert_eq!(granted(&c.release(1, 1)), vec![(2, 1)]);
        assert_eq!(granted(&c.release(2, 1)), vec![(3, 1)]);
    }

    #[test]
    fn cancelling_a_queued_request_consumes_no_permit() {
        let mut c = core(1, 10 * GIB);
        c.enqueue(req(1, 1, "a", 1));
        c.enqueue(req(1, 2, "b", 1));
        assert!(c.cancel(1, 2).is_empty());
        assert!(c.release(1, 1).is_empty());
        assert_eq!(c.in_flight(), 0);
    }

    #[test]
    fn cancelling_a_granted_request_keeps_budget_slot_and_object_until_permit_dropped() {
        let mut c = core(1, 10 * GIB);
        c.enqueue(req(1, 1, "a", 1));
        c.enqueue(req(2, 1, "a", 1));
        c.enqueue(req(2, 2, "b", 1));
        assert!(c.cancel(1, 1).is_empty());
        assert_eq!((c.in_flight(), c.bytes_in_flight()), (1, 1));
        assert_eq!(granted(&c.release(1, 1)), vec![(2, 1)]);
        assert_eq!(granted(&c.release(2, 1)), vec![(2, 2)]);
    }

    #[test]
    fn large_uploads_waiting_for_check_are_limited_to_four() {
        let mut c = core(1, 10 * GIB);
        for id in 0..4 {
            assert_eq!(
                granted(&c.enqueue(req(1, id, &id.to_string(), 1))),
                vec![(1, id)]
            );
            assert!(c.release_transfer_slot(1, id).is_empty());
        }
        assert!(c.enqueue(req(1, 4, "4", 1)).is_empty());
        assert_eq!(granted(&c.enqueue(small_req(2, 1, "small"))), vec![(2, 1)]);
        assert_eq!(granted(&c.release_budget(1, 2)), vec![(1, 4)]);
    }

    #[test]
    fn removing_session_drops_queued_requests_and_keeps_granted_uploads_until_released() {
        let mut c = core(2, 10 * GIB);
        c.enqueue(req(1, 1, "a", 1));
        c.enqueue(req(1, 2, "b", 1));
        c.enqueue(req(1, 3, "c", 1));
        c.enqueue(req(2, 1, "d", 1));
        c.enqueue(req(2, 2, "a", 1));
        assert!(c.remove_session(1).is_empty());
        assert_eq!(c.queued(1), 0);
        assert_eq!((c.in_flight(), c.bytes_in_flight()), (2, 2));
        assert_eq!(granted(&c.release(1, 2)), vec![(2, 1)]);
        assert_eq!(granted(&c.release(1, 1)), vec![(2, 2)]);
    }

    #[test]
    fn a_returned_budget_grants_others_but_keeps_its_object_led() {
        let mut c = core(1, 10 * GIB);
        c.enqueue(req(1, 1, "a", 1));
        assert!(c.enqueue(req(2, 1, "a", 1)).is_empty());
        assert!(c.enqueue(req(2, 2, "b", 1)).is_empty());
        assert_eq!(granted(&c.release_budget(1, 1)), vec![(2, 2)]);
        assert_eq!(c.in_flight(), 1);
        assert!(c.release(1, 1).is_empty());
        assert_eq!(granted(&c.release(2, 2)), vec![(2, 1)]);
    }

    #[test]
    fn a_received_upload_frees_its_slot_once_and_keeps_its_bytes_and_its_object() {
        let mut c = core(1, 10 * GIB);
        c.enqueue(req(1, 1, "a", 6 * GIB));
        c.enqueue(req(2, 1, "a", 1));
        c.enqueue(req(2, 2, "b", 4 * GIB));
        c.enqueue(req(2, 3, "c", 1));
        assert_eq!(granted(&c.release_transfer_slot(1, 1)), vec![(2, 2)]);
        assert!(c.release_transfer_slot(1, 1).is_empty());
        assert_eq!(c.bytes_in_flight(), 10 * GIB);
        assert!(
            c.release_transfer_slot(2, 2).is_empty(),
            "the bytes of both uploads are not stored yet"
        );
        assert_eq!(granted(&c.release(1, 1)), vec![(2, 1)]);
        assert_eq!(granted(&c.release_transfer_slot(2, 1)), vec![(2, 3)]);
    }

    #[test]
    fn an_oversized_upload_waits_for_received_bytes_to_be_stored() {
        let mut c = core(4, 10 * GIB);
        c.enqueue(req(1, 1, "a", 1));
        c.enqueue(req(2, 1, "big", 20 * GIB));
        assert!(c.release_transfer_slot(1, 1).is_empty());
        assert_eq!(granted(&c.release(1, 1)), vec![(2, 1)]);
    }
}
