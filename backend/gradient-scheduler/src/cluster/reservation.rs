/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use chrono::NaiveDateTime;
use gradient_entity::ids::ClusterJobId;

use super::planner::plan;
use super::{ClusterSnapshot, PendingCluster, Placement, ScoreLookup, Slot, SlotKind};

#[derive(Debug, Clone)]
pub struct Reservation {
    pub placement: Placement,
    pub kinds: Vec<SlotKind>,
    pub since: Instant,
}

impl Reservation {
    pub fn cluster(&self) -> ClusterJobId {
        self.placement.cluster
    }

    pub fn seats(&self) -> impl Iterator<Item = (&str, SlotKind)> {
        self.placement
            .seats
            .iter()
            .zip(&self.kinds)
            .map(|(seat, kind)| (seat.worker.as_str(), *kind))
    }

    pub fn holds(&self, worker: &str, kind: SlotKind) -> bool {
        self.seats().any(|(w, k)| w == worker && k == kind)
    }

    pub fn seats_worker(&self, worker: &str) -> bool {
        self.seats().any(|(w, _)| w == worker)
    }
}

pub struct AgingPolicy {
    pub reserve_after: chrono::Duration,
    pub timeout: Duration,
}

#[derive(Debug, Default)]
pub struct ReservationTimeoutSkipUntilByCluster(HashMap<ClusterJobId, Instant>);

impl ReservationTimeoutSkipUntilByCluster {
    pub fn record_cluster_reservation_timeout_until(
        &mut self,
        cluster: ClusterJobId,
        at: Instant,
        until: Instant,
    ) {
        self.0.retain(|_, skipped_until| *skipped_until > at);
        self.0.insert(cluster, until);
    }

    pub fn is_cluster_skipped_for_reservations(&self, cluster: ClusterJobId, at: Instant) -> bool {
        self.0.get(&cluster).is_some_and(|until| at < *until)
    }
}

pub enum AgingStep {
    Keep,
    Expire,
    ReservationTimedOut,
    Reserve(Reservation),
    Commit(Placement),
}

pub fn aging_step(
    snapshot: &ClusterSnapshot,
    skipped: &ReservationTimeoutSkipUntilByCluster,
    now: NaiveDateTime,
    at: Instant,
    policy: &AgingPolicy,
) -> AgingStep {
    match &snapshot.reservation {
        Some(held) => held_step(snapshot, held, at, policy),
        None => reserve_step(snapshot, skipped, now, at, policy),
    }
}

pub fn hide_reserved(snapshot: &mut ClusterSnapshot) {
    if let Some(held) = snapshot.reservation.clone() {
        snapshot.slots.retain(|s| !held.holds(&s.worker, s.kind));
    }
}

fn held_step(
    snapshot: &ClusterSnapshot,
    held: &Reservation,
    at: Instant,
    policy: &AgingPolicy,
) -> AgingStep {
    let Some(cluster) = snapshot.clusters.iter().find(|c| c.id == held.cluster()) else {
        return AgingStep::Expire;
    };
    if !held.seats().all(|seat| has_slot(&snapshot.connected, seat)) {
        return AgingStep::Expire;
    }
    if at.duration_since(held.since) >= policy.timeout {
        return AgingStep::ReservationTimedOut;
    }
    if !held.seats().all(|seat| has_slot(&snapshot.slots, seat)) {
        return AgingStep::Keep;
    }

    let seats: Vec<Slot> = snapshot
        .slots
        .iter()
        .filter(|s| held.seats_worker(&s.worker))
        .cloned()
        .collect();
    match plan(cluster, &seats, &snapshot.scores) {
        Some(placement) => AgingStep::Commit(placement),
        None => AgingStep::Expire,
    }
}

fn reserve_step(
    snapshot: &ClusterSnapshot,
    skipped: &ReservationTimeoutSkipUntilByCluster,
    now: NaiveDateTime,
    at: Instant,
    policy: &AgingPolicy,
) -> AgingStep {
    let candidates = waiting_clusters_past_reserve_after_delay(snapshot, now, policy)
        .into_iter()
        .filter(|c| !skipped.is_cluster_skipped_for_reservations(c.id, at));
    for cluster in candidates {
        if plan(cluster, &snapshot.slots, &snapshot.scores).is_some() {
            return AgingStep::Keep;
        }
        if let Some(placement) = plan(cluster, &snapshot.connected, &idle_first(snapshot, cluster))
        {
            return AgingStep::Reserve(Reservation {
                kinds: placement
                    .seats
                    .iter()
                    .map(|seat| SlotKind::from(&cluster.members[seat.member]))
                    .collect(),
                placement,
                since: at,
            });
        }
    }

    AgingStep::Keep
}

fn waiting_clusters_past_reserve_after_delay<'a>(
    snapshot: &'a ClusterSnapshot,
    now: NaiveDateTime,
    policy: &AgingPolicy,
) -> Vec<&'a PendingCluster> {
    let mut aged: Vec<&PendingCluster> = snapshot
        .clusters
        .iter()
        .filter(|c| {
            c.ready()
                && c.startable_since
                    .is_some_and(|since| now - since >= policy.reserve_after)
        })
        .collect();
    aged.sort_by_key(|c| (!c.prioritized(), c.queued_at));

    aged
}

/// An idle worker is keeping its score and a busy one is counting as unscored. The planner is then
/// seating idle workers wherever a full match is possible.
fn idle_first(snapshot: &ClusterSnapshot, cluster: &PendingCluster) -> ScoreLookup {
    let idle: HashSet<&str> = snapshot.slots.iter().map(|s| s.worker.as_str()).collect();
    let mut scores = ScoreLookup::new();
    for worker in &idle {
        for member in &cluster.members {
            let key = ((*worker).to_owned(), member.key.clone());
            let score = snapshot.scores.get(&key).cloned().unwrap_or_default();
            scores.insert(key, score);
        }
    }

    scores
}

fn has_slot(slots: &[Slot], (worker, kind): (&str, SlotKind)) -> bool {
    slots.iter().any(|s| s.worker == worker && s.kind == kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::ClusterMember;
    use crate::jobs::PendingJob;
    use crate::test_jobs::eval_job;
    use gradient_entity::ids::{ClusterJobId, ClusterMemberId};
    use gradient_pool::WorkerCaps;
    use gradient_types::ids::ProjectId;
    use gradient_wire::types::GradientCapabilities;

    fn slot(worker: &str) -> Slot {
        Slot {
            worker: worker.into(),
            kind: SlotKind::Eval,
            zone: None,
            caps: WorkerCaps {
                capabilities: GradientCapabilities {
                    eval: true,
                    ..Default::default()
                },
                protocol_version: *gradient_wire::PROTO_VERSIONS.end(),
                ..Default::default()
            },
            authorized: gradient_pool::ProjectAccess::AllProjects,
        }
    }

    fn cluster(members: usize, age_secs: i64, prioritized: bool) -> PendingCluster {
        let peer = ProjectId::now_v7();
        PendingCluster {
            id: ClusterJobId::now_v7(),
            same_zone: false,
            queued_at: gradient_types::now() - chrono::Duration::seconds(age_secs),
            startable_since: Some(gradient_types::now() - chrono::Duration::seconds(age_secs)),
            expected: members,
            members: (0..members)
                .map(|i| ClusterMember {
                    id: ClusterMemberId::now_v7(),
                    role: format!("r{i}"),
                    primary: false,
                    pin: None,
                    key: format!("eval:{i}"),
                    job: Some(PendingJob::Eval(crate::jobs::PendingEvalJob {
                        prioritized,
                        ..eval_job(peer)
                    })),
                    split: false,
                    min_free_ram_mb: None,
                })
                .collect(),
            not_before: None,
        }
    }

    fn snapshot(
        clusters: Vec<PendingCluster>,
        idle: &[&str],
        connected: &[&str],
    ) -> ClusterSnapshot {
        ClusterSnapshot {
            clusters,
            slots: idle.iter().map(|w| slot(w)).collect(),
            connected: connected.iter().map(|w| slot(w)).collect(),
            scores: Default::default(),
            reservation: None,
        }
    }

    fn policy() -> AgingPolicy {
        AgingPolicy {
            reserve_after: chrono::Duration::seconds(600),
            timeout: Duration::from_secs(1800),
        }
    }

    fn step(snapshot: &ClusterSnapshot) -> AgingStep {
        aging_step(
            snapshot,
            &ReservationTimeoutSkipUntilByCluster::default(),
            gradient_types::now(),
            Instant::now(),
            &policy(),
        )
    }

    fn reserved(step: AgingStep) -> Reservation {
        match step {
            AgingStep::Reserve(r) => r,
            _ => panic!("expected a reservation"),
        }
    }

    #[test]
    fn a_young_or_underserved_cluster_reserves_nothing() {
        let young = snapshot(vec![cluster(2, 60, false)], &["w1"], &["w1", "w2"]);
        assert!(matches!(step(&young), AgingStep::Keep));

        let short = snapshot(vec![cluster(3, 700, false)], &[], &["w1", "w2"]);
        assert!(matches!(step(&short), AgingStep::Keep));
    }

    #[test]
    fn an_old_cluster_that_only_now_can_start_reserves_nothing() {
        let mut late = cluster(2, 7_000, false);
        late.startable_since = Some(gradient_types::now());
        let s = snapshot(vec![late], &[], &["w1", "w2"]);

        assert!(matches!(step(&s), AgingStep::Keep));
    }

    #[test]
    fn an_old_cluster_reserves_idle_workers_first() {
        let s = snapshot(vec![cluster(2, 700, false)], &["w3"], &["w1", "w2", "w3"]);

        let r = reserved(step(&s));

        assert!(r.seats_worker("w3"));
        assert_eq!(r.seats().count(), 2);
    }

    #[test]
    fn the_prioritized_cluster_reserves_first() {
        let old = cluster(2, 900, false);
        let urgent = cluster(2, 700, true);
        let urgent_id = urgent.id;
        let s = snapshot(vec![old, urgent], &[], &["w1", "w2"]);

        assert_eq!(reserved(step(&s)).cluster(), urgent_id);
    }

    #[test]
    fn a_reservation_commits_only_once_every_seat_is_idle() {
        let c = cluster(2, 700, false);
        let mut s = snapshot(vec![c], &[], &["w1", "w2"]);
        s.reservation = Some(reserved(step(&s)));

        s.slots = vec![slot("w1")];
        assert!(matches!(step(&s), AgingStep::Keep));

        s.slots = vec![slot("w1"), slot("w2")];
        assert!(matches!(step(&s), AgingStep::Commit(_)));
    }

    #[test]
    fn a_held_reservation_blocks_a_second() {
        let first = cluster(2, 800, false);
        let mut s = snapshot(
            vec![first, cluster(2, 700, false)],
            &[],
            &["w1", "w2", "w3", "w4"],
        );
        s.reservation = Some(reserved(step(&s)));

        assert!(matches!(step(&s), AgingStep::Keep));
    }

    #[test]
    fn a_timed_out_cluster_waits_one_aging_period_while_another_reserves() {
        let stale = cluster(2, 900, false);
        let other = cluster(2, 700, false);
        let (stale_id, other_id) = (stale.id, other.id);
        let mut s = snapshot(vec![stale, other], &[], &["w1", "w2"]);
        let mut r = reserved(step(&s));
        assert_eq!(r.cluster(), stale_id);
        r.since = Instant::now() - Duration::from_secs(1801);
        s.reservation = Some(r);
        assert!(matches!(step(&s), AgingStep::ReservationTimedOut));

        let at = Instant::now();
        let mut skipped = ReservationTimeoutSkipUntilByCluster::default();
        skipped.record_cluster_reservation_timeout_until(
            stale_id,
            at,
            at + Duration::from_secs(600),
        );
        s.reservation = None;
        let renewed = aging_step(&s, &skipped, gradient_types::now(), at, &policy());
        assert_eq!(reserved(renewed).cluster(), other_id);

        let later = at + Duration::from_secs(601);
        let rested = aging_step(&s, &skipped, gradient_types::now(), later, &policy());
        assert_eq!(reserved(rested).cluster(), stale_id);
    }

    #[test]
    fn an_unplaceable_oldest_cluster_lets_a_younger_one_reserve() {
        let mut pinned = cluster(2, 900, false);
        pinned.members[0].pin = Some("offline".into());
        let younger = cluster(2, 700, false);
        let younger_id = younger.id;
        let s = snapshot(vec![pinned, younger], &[], &["w1", "w2"]);

        assert_eq!(reserved(step(&s)).cluster(), younger_id);
    }

    fn aged_reservation() -> ClusterSnapshot {
        let c = cluster(2, 700, false);
        let mut s = snapshot(vec![c], &[], &["w1", "w2"]);
        s.reservation = Some(reserved(step(&s)));
        s
    }

    #[test]
    fn a_reservation_whose_cluster_or_seat_disappears_expires() {
        let mut unfit = aged_reservation();
        let mut no_eval = slot("w1");
        no_eval.caps.capabilities.eval = false;
        unfit.slots = vec![no_eval, slot("w2")];
        assert!(matches!(step(&unfit), AgingStep::Expire));

        let mut lost_seat = aged_reservation();
        lost_seat.connected = vec![slot("w1")];
        assert!(matches!(step(&lost_seat), AgingStep::Expire));

        let mut vanished = aged_reservation();
        vanished.clusters.clear();
        assert!(matches!(step(&vanished), AgingStep::Expire));
    }

    #[test]
    fn seats_reserved_for_another_cluster_are_hidden_from_planning() {
        let old = cluster(2, 700, false);
        let young = cluster(2, 10, false);
        let young_id = young.id;
        let mut s = snapshot(vec![old, young], &[], &["w1", "w2"]);
        s.reservation = Some(reserved(step(&s)));
        s.slots = vec![slot("w1"), slot("w2"), slot("w3")];

        hide_reserved(&mut s);

        let open: Vec<&str> = s.slots.iter().map(|x| x.worker.as_str()).collect();
        assert_eq!(open, ["w3"]);
        let young = s.clusters.iter().find(|c| c.id == young_id).expect("young");
        assert!(plan(young, &s.slots, &s.scores).is_none());
    }
}
