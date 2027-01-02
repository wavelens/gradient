/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use gradient_util::sync::Mutex;
use gradient_wire::messages::JobKind;
use tokio::sync::watch;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
struct SessionJobSlotDemand {
    used: u32,
    demand: u32,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
struct SessionSlotEntry {
    connected: bool,
    split_evaluation_member: bool,
    kinds: [SessionJobSlotDemand; 3],
}

pub(crate) type HasMemoryForOneMore = Arc<dyn Fn(u32) -> bool + Send + Sync>;

pub(crate) struct JobSlotCounts {
    max_jobs_per_kind: [AtomicU32; 3],
    sessions: Mutex<BTreeMap<u64, SessionSlotEntry>>,
    next_session_id: AtomicU64,
    counts_changed_sender: watch::Sender<()>,
    check_ram_for_extra_eval: Option<HasMemoryForOneMore>,
}

impl JobSlotCounts {
    pub(crate) fn new(max_flake: u32, max_build: u32, max_exec: u32) -> Arc<Self> {
        Self::with_ram_check([max_flake, max_build, max_exec], None)
    }

    pub(crate) fn new_without_evaluation_limit(
        max_build: u32,
        max_exec: u32,
        check_ram_for_extra_eval: HasMemoryForOneMore,
    ) -> Arc<Self> {
        Self::with_ram_check([1, max_build, max_exec], Some(check_ram_for_extra_eval))
    }

    fn with_ram_check(
        max_jobs_per_kind: [u32; 3],
        check_ram_for_extra_eval: Option<HasMemoryForOneMore>,
    ) -> Arc<Self> {
        Arc::new(Self {
            max_jobs_per_kind: max_jobs_per_kind.map(AtomicU32::new),
            sessions: Mutex::default(),
            next_session_id: AtomicU64::new(0),
            counts_changed_sender: watch::Sender::new(()),
            check_ram_for_extra_eval,
        })
    }

    pub(crate) fn set_max_from_running(&self, max_for_running: impl FnOnce(u32) -> u32) {
        let sessions = self.sessions.lock();
        let max = max_for_running(sum_used_for_kind(&sessions, EVALUATION_INDEX));
        let changed = self.max_jobs_per_kind[EVALUATION_INDEX].swap(max, Ordering::Relaxed) != max;
        drop(sessions);
        if changed {
            self.counts_changed_sender.send_replace(());
        }
    }

    fn refresh_evaluation_max(&self, sessions: &BTreeMap<u64, SessionSlotEntry>) -> bool {
        if self.check_ram_for_extra_eval.is_none() {
            return false;
        }
        let max = sum_used_for_kind(sessions, EVALUATION_INDEX).max(1);
        self.max_jobs_per_kind[EVALUATION_INDEX].swap(max, Ordering::Relaxed) != max
    }

    fn has_memory_beside_running(
        &self,
        sessions: &BTreeMap<u64, SessionSlotEntry>,
        index: usize,
    ) -> bool {
        let running = sum_used_for_kind(sessions, index);
        index != EVALUATION_INDEX
            || running == 0
            || self
                .check_ram_for_extra_eval
                .as_ref()
                .is_none_or(|has_memory| has_memory(running))
    }

    pub(crate) fn register_session(self: &Arc<Self>) -> SessionSlots {
        let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        self.sessions.lock().insert(session_id, Default::default());
        self.counts_changed_sender.send_replace(());
        SessionSlots {
            slot_usage: SessionSlotUsage {
                shared_counts: Arc::clone(self),
                session_id,
            },
            change_receiver: self.counts_changed_sender.subscribe(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct SessionSlotUsage {
    shared_counts: Arc<JobSlotCounts>,
    session_id: u64,
}

impl SessionSlotUsage {
    pub(crate) fn set_used_if_disconnected(&self, kind: &JobKind, count: impl FnOnce() -> u32) {
        self.change_entry_and_notify(|entry| {
            if !entry.connected {
                entry.kinds[job_kind_index(kind)].used = count();
            }
        });
    }

    pub(crate) fn set_split_evaluation_member_if_disconnected(
        &self,
        is_member: impl FnOnce() -> bool,
    ) {
        self.change_entry_and_notify(|entry| {
            if !entry.connected {
                entry.split_evaluation_member = is_member();
            }
        });
    }

    fn change_entry_and_notify<T>(
        &self,
        change: impl FnOnce(&mut SessionSlotEntry) -> T,
    ) -> Option<T> {
        let mut sessions = self.shared_counts.sessions.lock();
        let entry = sessions.get_mut(&self.session_id)?;
        let before = *entry;
        let result = change(entry);
        let changed = *entry != before;
        if entry.kinds[EVALUATION_INDEX].used != before.kinds[EVALUATION_INDEX].used {
            self.shared_counts.refresh_evaluation_max(&sessions);
        }
        drop(sessions);
        if changed {
            self.shared_counts.counts_changed_sender.send_replace(());
        }
        Some(result)
    }
}

pub(crate) struct SessionSlots {
    slot_usage: SessionSlotUsage,
    change_receiver: watch::Receiver<()>,
}

impl SessionSlots {
    pub(crate) fn usage(&self) -> SessionSlotUsage {
        self.slot_usage.clone()
    }

    pub(crate) fn set_used_job_count(&self, kind: &JobKind, used: u32) {
        self.change_kind_counts_and_notify(kind, |counts| counts.used = used);
    }

    pub(crate) fn set_has_split_evaluation_member(&self, is_member: bool) {
        self.slot_usage
            .change_entry_and_notify(|entry| entry.split_evaluation_member = is_member);
    }

    pub(crate) fn set_ready_job_count(&self, kind: &JobKind, ready: u32) {
        self.change_kind_counts_and_notify(kind, |counts| counts.demand = ready);
    }

    pub(crate) fn set_request_job_unanswered(&self, kind: &JobKind, unanswered: bool) {
        self.change_kind_counts_and_notify(kind, |counts| counts.demand = u32::from(unanswered));
    }

    pub(crate) fn mark_connected(&self) {
        self.slot_usage
            .change_entry_and_notify(|entry| entry.connected = true);
    }

    pub(crate) fn mark_disconnected(&self) {
        self.slot_usage.change_entry_and_notify(|entry| {
            entry.connected = false;
            drop_demand(entry);
        });
    }

    pub(crate) fn stop_taking_jobs(&self) {
        self.slot_usage.change_entry_and_notify(drop_demand);
    }

    pub(crate) fn try_reserve_job_slot(
        &self,
        kind: &JobKind,
        occupied: u32,
        own_demand: Option<u32>,
        split_evaluation_member: bool,
    ) -> Result<(), u32> {
        let SessionSlotUsage {
            shared_counts,
            session_id,
        } = &self.slot_usage;
        let index = job_kind_index(kind);
        let mut sessions = shared_counts.sessions.lock();
        let Some(before) = sessions.get(session_id).copied() else {
            return Err(0);
        };
        let set_used = |sessions: &mut BTreeMap<u64, SessionSlotEntry>, used| {
            if let Some(own) = sessions.get_mut(session_id) {
                own.kinds[index].used = used;
            }
        };
        set_used(&mut sessions, occupied);
        let mut limit = job_limit(shared_counts, &sessions, *session_id, index, own_demand);
        let mut reserved = occupied < limit;
        if reserved && !shared_counts.has_memory_beside_running(&sessions, index) {
            reserved = false;
            limit = occupied;
        }
        if reserved {
            set_used(&mut sessions, occupied + 1);
            if let Some(own) = sessions.get_mut(session_id) {
                own.split_evaluation_member |= split_evaluation_member;
            }
        }
        let max_changed =
            index == EVALUATION_INDEX && shared_counts.refresh_evaluation_max(&sessions);
        let changed = max_changed || sessions.get(session_id) != Some(&before);
        drop(sessions);
        if changed {
            shared_counts.counts_changed_sender.send_replace(());
        }
        if reserved { Ok(()) } else { Err(limit) }
    }

    pub(crate) fn job_limit_for_kind(&self, kind: &JobKind) -> u32 {
        self.job_limit(kind, None)
    }

    pub(crate) fn job_limit_for_kind_with_one_request(&self, kind: &JobKind) -> u32 {
        self.job_limit(kind, Some(1))
    }

    #[cfg(test)]
    pub(crate) fn used_slot_count(&self, kind: &JobKind) -> u32 {
        self.slot_usage
            .change_entry_and_notify(|entry| entry.kinds[job_kind_index(kind)].used)
            .unwrap_or(0)
    }

    pub(crate) async fn changed(&mut self) {
        let _ = self.change_receiver.changed().await;
    }

    fn job_limit(&self, kind: &JobKind, own_demand: Option<u32>) -> u32 {
        let shared_counts = &self.slot_usage.shared_counts;
        let sessions = shared_counts.sessions.lock();
        job_limit(
            shared_counts,
            &sessions,
            self.slot_usage.session_id,
            job_kind_index(kind),
            own_demand,
        )
    }

    fn change_kind_counts_and_notify(
        &self,
        kind: &JobKind,
        change: impl FnOnce(&mut SessionJobSlotDemand),
    ) {
        self.slot_usage
            .change_entry_and_notify(|entry| change(&mut entry.kinds[job_kind_index(kind)]));
    }
}

impl Drop for SessionSlots {
    fn drop(&mut self) {
        let shared_counts = &self.slot_usage.shared_counts;
        let mut sessions = shared_counts.sessions.lock();
        sessions.remove(&self.slot_usage.session_id);
        shared_counts.refresh_evaluation_max(&sessions);
        drop(sessions);
        shared_counts.counts_changed_sender.send_replace(());
    }
}

fn drop_demand(entry: &mut SessionSlotEntry) {
    for counts in &mut entry.kinds {
        counts.demand = 0;
    }
}

fn sum_used_for_kind(sessions: &BTreeMap<u64, SessionSlotEntry>, index: usize) -> u32 {
    sessions
        .values()
        .map(|entry| entry.kinds[index].used)
        .fold(0, u32::saturating_add)
}

fn job_limit(
    shared_counts: &JobSlotCounts,
    sessions: &BTreeMap<u64, SessionSlotEntry>,
    session_id: u64,
    index: usize,
    own_demand: Option<u32>,
) -> u32 {
    let Some(own) = sessions.get(&session_id) else {
        return 0;
    };
    let own_used = own.kinds[index].used;
    if index == EVALUATION_INDEX && sessions.values().any(|entry| entry.split_evaluation_member) {
        return own_used;
    }
    let max_jobs = shared_counts.max_jobs_per_kind[index].load(Ordering::Relaxed);
    let free = max_jobs.saturating_sub(sum_used_for_kind(sessions, index));
    let connected: Vec<(u64, u32)> = sessions
        .iter()
        .filter(|(_, entry)| entry.connected)
        .map(|(id, entry)| {
            let demand = entry.kinds[index].demand;
            (*id, demand.min(max_jobs))
        })
        .collect();
    let Some(own_position) = connected.iter().position(|(id, _)| *id == session_id) else {
        return own_used;
    };
    if connected.len() == 1 {
        return own_used.saturating_add(free);
    }
    let mut demand: Vec<u32> = connected.iter().map(|(_, demand)| *demand).collect();
    if let Some(own_demand) = own_demand {
        demand[own_position] = own_demand;
    }
    own_used.saturating_add(split_free_slots_by_demand(free, &demand)[own_position])
}

pub(crate) const JOB_KINDS_BY_INDEX: [JobKind; 3] = [JobKind::Flake, JobKind::Build, JobKind::Exec];

const EVALUATION_INDEX: usize = 0;

pub(crate) fn job_kind_index(kind: &JobKind) -> usize {
    match kind {
        JobKind::Flake => EVALUATION_INDEX,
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
    use gradient_wire::messages::JobKind::{Build, Flake};
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    fn connected_session(counts: &Arc<JobSlotCounts>) -> SessionSlots {
        let session = counts.register_session();
        session.mark_connected();
        session
    }

    fn counts_on_a_host_with_free_memory() -> (Arc<JobSlotCounts>, Arc<AtomicBool>) {
        let memory_free = Arc::new(AtomicBool::new(true));
        let check = Arc::clone(&memory_free);
        let counts = JobSlotCounts::new_without_evaluation_limit(
            8,
            0,
            Arc::new(move |_| check.load(Ordering::Relaxed)),
        );
        (counts, memory_free)
    }

    #[test]
    fn an_evaluation_after_an_ended_one_waits_for_a_fresh_memory_check() {
        let (counts, memory_free) = counts_on_a_host_with_free_memory();
        let session = connected_session(&counts);
        assert_eq!(session.try_reserve_job_slot(&Flake, 0, None, false), Ok(()));
        assert_eq!(session.try_reserve_job_slot(&Flake, 1, None, false), Err(1));
        counts.set_max_from_running(|running| running + 1);
        assert_eq!(session.try_reserve_job_slot(&Flake, 1, None, false), Ok(()));
        assert_eq!(session.job_limit_for_kind(&Flake), 2);

        memory_free.store(false, Ordering::Relaxed);
        session.set_used_job_count(&Flake, 1);

        assert_eq!(session.job_limit_for_kind(&Flake), 1);
        assert_eq!(session.try_reserve_job_slot(&Flake, 1, None, false), Err(1));
    }

    #[test]
    fn memory_that_filled_up_after_the_permission_declines_the_evaluation() {
        let (counts, memory_free) = counts_on_a_host_with_free_memory();
        let session = connected_session(&counts);
        session.set_used_job_count(&Flake, 1);
        counts.set_max_from_running(|running| running + 1);
        assert_eq!(session.job_limit_for_kind(&Flake), 2);

        memory_free.store(false, Ordering::Relaxed);

        assert_eq!(session.try_reserve_job_slot(&Flake, 1, None, false), Err(1));
        assert_eq!(session.job_limit_for_kind(&Flake), 1);
        assert_eq!(session.used_slot_count(&Flake), 1);
    }

    #[test]
    fn a_session_that_ends_takes_the_evaluation_permission_with_it() {
        let (counts, _) = counts_on_a_host_with_free_memory();
        let ended = connected_session(&counts);
        let session = connected_session(&counts);
        ended.set_used_job_count(&Flake, 1);
        session.set_used_job_count(&Flake, 1);
        assert_eq!(session.job_limit_for_kind(&Flake), 1);
        counts.set_max_from_running(|running| running + 1);

        drop(ended);

        assert_eq!(session.job_limit_for_kind(&Flake), 1);
    }

    #[test]
    fn a_fixed_evaluation_number_ignores_started_and_ended_evaluations() {
        let counts = JobSlotCounts::new(2, 8, 0);
        let session = connected_session(&counts);
        assert_eq!(session.try_reserve_job_slot(&Flake, 0, None, false), Ok(()));
        assert_eq!(session.try_reserve_job_slot(&Flake, 1, None, false), Ok(()));
        assert_eq!(session.try_reserve_job_slot(&Flake, 2, None, false), Err(2));

        session.set_used_job_count(&Flake, 1);

        assert_eq!(session.job_limit_for_kind(&Flake), 2);
        assert_eq!(session.try_reserve_job_slot(&Flake, 1, None, false), Ok(()));
    }

    #[test]
    fn a_disconnected_session_keeps_its_used_slots_but_not_its_demand() {
        let counts = JobSlotCounts::new(4, 8, 0);
        let outbound = connected_session(&counts);
        let dialled = connected_session(&counts);
        outbound.set_ready_job_count(&Build, 5);
        outbound.set_used_job_count(&Build, 2);
        dialled.set_used_job_count(&Build, 1);

        outbound.mark_disconnected();

        assert_eq!(dialled.job_limit_for_kind(&Build), 1 + (8 - 2 - 1));
    }

    #[test]
    fn two_sessions_racing_for_the_last_free_slot_get_it_once() {
        let counts = JobSlotCounts::new(4, 8, 0);
        let a = connected_session(&counts);
        let b = connected_session(&counts);
        a.set_request_job_unanswered(&Build, true);
        b.set_request_job_unanswered(&Build, true);

        assert_eq!(a.try_reserve_job_slot(&Build, 7, Some(1), false), Ok(()));
        a.set_request_job_unanswered(&Build, false);

        assert_eq!(b.try_reserve_job_slot(&Build, 0, Some(1), false), Err(0));
        assert_eq!(a.used_slot_count(&Build) + b.used_slot_count(&Build), 8);
    }

    #[test]
    fn split_evaluation_blocks_other_sessions_allows_builds_then_releases_slot() {
        let counts = JobSlotCounts::new(4, 8, 0);
        let split = connected_session(&counts);
        let other = connected_session(&counts);
        other.set_ready_job_count(&Flake, 5);
        other.set_ready_job_count(&Build, 5);
        split.set_used_job_count(&Flake, 1);
        split.set_has_split_evaluation_member(true);

        assert_eq!(split.job_limit_for_kind(&Flake), 1);
        assert_eq!(other.job_limit_for_kind(&Flake), 0);
        assert_eq!(other.try_reserve_job_slot(&Flake, 0, None, false), Err(0));
        assert_eq!(other.job_limit_for_kind(&Build), 8);

        split.set_used_job_count(&Flake, 0);
        split.set_has_split_evaluation_member(false);
        assert_eq!(other.job_limit_for_kind(&Flake), 4);
    }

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
        let a = connected_session(&counts);
        let b = connected_session(&counts);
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
        let a = connected_session(&counts);
        let b = connected_session(&counts);
        a.set_ready_job_count(&Build, 5);
        b.set_ready_job_count(&Build, 0);

        assert_eq!(a.job_limit_for_kind(&Build), 8);
        assert_eq!(b.job_limit_for_kind(&Build), 0);
    }

    #[test]
    fn a_session_cannot_claim_more_demand_than_the_worker_has_slots() {
        let counts = JobSlotCounts::new(4, 8, 0);
        let greedy = connected_session(&counts);
        let busy = connected_session(&counts);
        greedy.set_ready_job_count(&Build, u32::MAX);
        busy.set_ready_job_count(&Build, 8);

        assert_eq!(busy.job_limit_for_kind(&Build), 4);
    }

    #[test]
    fn a_single_session_gets_the_full_maximum_without_demand() {
        let counts = JobSlotCounts::new(4, 8, 0);
        let a = connected_session(&counts);

        assert_eq!(a.job_limit_for_kind(&Build), 8);
    }

    #[test]
    fn an_old_protocol_session_with_an_unanswered_request_shares_with_a_new_session() {
        let counts = JobSlotCounts::new(4, 8, 0);
        let old = connected_session(&counts);
        let new = connected_session(&counts);
        old.set_request_job_unanswered(&Build, true);
        new.set_ready_job_count(&Build, 99);

        assert_eq!(old.job_limit_for_kind(&Build), 1);
        assert_eq!(new.job_limit_for_kind(&Build), 7);

        old.set_request_job_unanswered(&Build, false);
        assert_eq!(new.job_limit_for_kind(&Build), 8);
    }

    #[test]
    fn running_jobs_are_counted_over_all_sessions() {
        let counts = JobSlotCounts::new(4, 8, 0);
        let outbound = connected_session(&counts);
        let dialled = connected_session(&counts);
        outbound.set_used_job_count(&Flake, 2);
        dialled.set_used_job_count(&Flake, 1);
        dialled.set_used_job_count(&Build, 5);
        outbound.mark_disconnected();

        let mut running = 0;
        counts.set_max_from_running(|count| {
            running = count;
            count
        });
        assert_eq!(running, 3);
    }

    #[tokio::test]
    async fn only_a_changed_evaluation_maximum_wakes_the_sessions() {
        let (counts, _) = counts_on_a_host_with_free_memory();
        let mut session = connected_session(&counts);
        session.set_used_job_count(&Flake, 1);
        session.changed().await;

        counts.set_max_from_running(|running| running);
        assert!(!session.change_receiver.has_changed().unwrap());
        counts.set_max_from_running(|running| running + 1);

        assert!(session.change_receiver.has_changed().unwrap());
        assert_eq!(session.job_limit_for_kind(&Flake), 2);
        assert_eq!(session.job_limit_for_kind(&Build), 8);
    }

    #[tokio::test]
    async fn an_ended_session_returns_its_slots() {
        let counts = JobSlotCounts::new(4, 8, 0);
        let mut a = connected_session(&counts);
        let b = connected_session(&counts);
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
