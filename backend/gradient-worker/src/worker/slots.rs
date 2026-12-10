/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gradient_util::sync::Mutex;
use gradient_wire::messages::JobKind;
use tokio::sync::watch;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
struct SessionJobSlotDemand {
    used: u32,
    demand: u32,
}

pub(crate) struct JobSlotCounts {
    max_jobs_per_kind: [u32; 3],
    sessions: Mutex<BTreeMap<u64, [SessionJobSlotDemand; 3]>>,
    next_session_id: AtomicU64,
    counts_changed_sender: watch::Sender<()>,
}

impl JobSlotCounts {
    pub(crate) fn new(max_flake: u32, max_build: u32, max_exec: u32) -> Arc<Self> {
        Arc::new(Self {
            max_jobs_per_kind: [max_flake, max_build, max_exec],
            sessions: Mutex::default(),
            next_session_id: AtomicU64::new(0),
            counts_changed_sender: watch::Sender::new(()),
        })
    }

    pub(crate) fn register_session(self: &Arc<Self>) -> SessionSlots {
        let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        self.sessions.lock().insert(session_id, Default::default());
        self.counts_changed_sender.send_replace(());
        SessionSlots {
            shared_counts: Arc::clone(self),
            session_id,
            change_receiver: self.counts_changed_sender.subscribe(),
        }
    }
}

pub(crate) struct SessionSlots {
    shared_counts: Arc<JobSlotCounts>,
    session_id: u64,
    change_receiver: watch::Receiver<()>,
}

impl SessionSlots {
    pub(crate) fn set_used_job_count(&self, kind: &JobKind, used: u32) {
        self.change_kind_counts_and_notify(kind, |counts| counts.used = used);
    }

    pub(crate) fn set_ready_job_count(&self, kind: &JobKind, ready: u32) {
        self.change_kind_counts_and_notify(kind, |counts| counts.demand = ready);
    }

    pub(crate) fn set_request_job_unanswered(&self, kind: &JobKind, unanswered: bool) {
        self.change_kind_counts_and_notify(kind, |counts| counts.demand = u32::from(unanswered));
    }

    pub(crate) fn job_limit_for_kind(&self, kind: &JobKind) -> u32 {
        let index = job_kind_index(kind);
        let sessions = self.shared_counts.sessions.lock();
        let Some(own) = sessions.keys().position(|id| *id == self.session_id) else {
            return 0;
        };
        let kind_counts: Vec<SessionJobSlotDemand> =
            sessions.values().map(|counts| counts[index]).collect();
        let used_by_all = kind_counts
            .iter()
            .map(|counts| counts.used)
            .fold(0, u32::saturating_add);
        let free = self.shared_counts.max_jobs_per_kind[index].saturating_sub(used_by_all);
        let own_used = kind_counts[own].used;
        if kind_counts.len() == 1 {
            return own_used.saturating_add(free);
        }
        let demand: Vec<u32> = kind_counts.iter().map(|counts| counts.demand).collect();
        own_used.saturating_add(split_free_slots_by_demand(free, &demand)[own])
    }

    pub(crate) async fn changed(&mut self) {
        let _ = self.change_receiver.changed().await;
    }

    fn change_kind_counts_and_notify(
        &self,
        kind: &JobKind,
        change: impl FnOnce(&mut SessionJobSlotDemand),
    ) {
        let mut sessions = self.shared_counts.sessions.lock();
        let Some(counts) = sessions.get_mut(&self.session_id) else {
            return;
        };
        let kind_counts = &mut counts[job_kind_index(kind)];
        let before = *kind_counts;
        change(kind_counts);
        let changed = *kind_counts != before;
        drop(sessions);
        if changed {
            self.shared_counts.counts_changed_sender.send_replace(());
        }
    }
}

impl Drop for SessionSlots {
    fn drop(&mut self) {
        self.shared_counts.sessions.lock().remove(&self.session_id);
        self.shared_counts.counts_changed_sender.send_replace(());
    }
}

fn job_kind_index(kind: &JobKind) -> usize {
    match kind {
        JobKind::Flake => 0,
        JobKind::Build => 1,
        JobKind::Exec => 2,
    }
}

pub(crate) fn split_free_slots_by_demand(free: u32, demand_by_session: &[u32]) -> Vec<u32> {
    let mut shares = vec![0; demand_by_session.len()];
    let mut asking: Vec<usize> = (0..demand_by_session.len())
        .filter(|&session| demand_by_session[session] > 0)
        .collect();
    asking.sort_by_key(|&session| Reverse(demand_by_session[session]));

    let asking_count = u32::try_from(asking.len()).unwrap_or(u32::MAX);
    if free <= asking_count {
        for &session in asking.iter().take(free as usize) {
            shares[session] = 1;
        }
        return shares;
    }

    let rest = free - asking_count;
    let total_demand: u64 = asking
        .iter()
        .map(|&session| u64::from(demand_by_session[session]))
        .sum();
    let mut handed_out = 0;
    for &session in &asking {
        let extra = u64::from(rest) * u64::from(demand_by_session[session]) / total_demand;
        let extra = u32::try_from(extra).unwrap_or(0);
        shares[session] = 1 + extra;
        handed_out += extra;
    }
    for &session in asking.iter().take((rest - handed_out) as usize) {
        shares[session] += 1;
    }
    shares
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_wire::messages::JobKind::Build;
    use std::time::Duration;

    #[test]
    fn split_gives_every_session_with_demand_at_least_one_slot() {
        assert_eq!(split_free_slots_by_demand(3, &[100, 1, 1]), vec![1, 1, 1]);
        assert_eq!(split_free_slots_by_demand(10, &[90, 10, 0]), vec![9, 1, 0]);
        assert_eq!(split_free_slots_by_demand(2, &[5, 9, 1]), vec![1, 1, 0]);
        assert_eq!(split_free_slots_by_demand(4, &[0, 0]), vec![0, 0]);
    }

    #[test]
    fn two_sessions_never_exceed_the_maximum_together() {
        let counts = JobSlotCounts::new(4, 8, 0);
        let a = counts.register_session();
        let b = counts.register_session();
        a.set_ready_job_count(&Build, 50);
        b.set_ready_job_count(&Build, 50);
        a.set_used_job_count(&Build, 3);
        b.set_used_job_count(&Build, 2);

        let (limit_a, limit_b) = (a.job_limit_for_kind(&Build), b.job_limit_for_kind(&Build));
        assert_eq!(limit_a + limit_b, 8);
        assert!(limit_a >= 3);
        assert!(limit_b >= 2);
    }

    #[test]
    fn the_only_session_with_demand_gets_all_free_slots() {
        let counts = JobSlotCounts::new(4, 8, 0);
        let a = counts.register_session();
        let b = counts.register_session();
        a.set_ready_job_count(&Build, 5);
        b.set_ready_job_count(&Build, 0);

        assert_eq!(a.job_limit_for_kind(&Build), 8);
        assert_eq!(b.job_limit_for_kind(&Build), 0);
    }

    #[test]
    fn a_single_session_gets_the_full_maximum_without_demand() {
        let counts = JobSlotCounts::new(4, 8, 0);
        let a = counts.register_session();

        assert_eq!(a.job_limit_for_kind(&Build), 8);
    }

    #[test]
    fn an_old_protocol_session_with_an_unanswered_request_shares_with_a_new_session() {
        let counts = JobSlotCounts::new(4, 8, 0);
        let old = counts.register_session();
        let new = counts.register_session();
        old.set_request_job_unanswered(&Build, true);
        new.set_ready_job_count(&Build, 99);

        assert_eq!(old.job_limit_for_kind(&Build), 1);
        assert_eq!(new.job_limit_for_kind(&Build), 7);

        old.set_request_job_unanswered(&Build, false);
        assert_eq!(new.job_limit_for_kind(&Build), 8);
    }

    #[tokio::test]
    async fn an_ended_session_returns_its_slots() {
        let counts = JobSlotCounts::new(4, 8, 0);
        let mut a = counts.register_session();
        let b = counts.register_session();
        a.set_ready_job_count(&Build, 3);
        b.set_used_job_count(&Build, 6);
        a.changed().await;
        assert_eq!(a.job_limit_for_kind(&Build), 2);

        drop(b);

        tokio::time::timeout(Duration::from_secs(1), a.changed())
            .await
            .expect("dropping a session wakes the other sessions");
        assert_eq!(a.job_limit_for_kind(&Build), 8);
    }
}
