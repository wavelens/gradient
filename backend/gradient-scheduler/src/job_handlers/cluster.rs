/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;
use std::time::{Duration, Instant};

use gradient_db::exec_jobs::attempts;
use gradient_db::scheduling::assignment_record::{ClaimGate, exec_job_of_key, shared_build_of_key};
use gradient_db::scheduling::cluster::{ClaimMember, ClusterClaim};
use gradient_pool::session_port::SessionSignal;
use gradient_types::ids::{ClusterAttemptId, ClusterJobId};
use gradient_util::supervision::{Pass, PassError};
use gradient_wire::types::{ClusterAddress, ClusterMembership, ClusterPeer};
use tokio::sync::Notify;
use tracing::{debug, info, warn};

const RESOLVED_ATTEMPT_TTL: Duration = Duration::from_secs(600);

pub(crate) struct ClusterDispatch {
    pub(crate) scheduler: Arc<Scheduler>,
}

impl Pass for ClusterDispatch {
    const NAME: &'static str = "cluster-dispatch";
    const BUDGET: Duration = crate::loops::ASSIGN_BUDGET;

    fn period(&self) -> Duration {
        crate::loops::ASSIGN_TICK
    }

    fn wake(&self) -> Option<Arc<Notify>> {
        Some(Arc::clone(&self.scheduler.cluster.wake))
    }

    async fn run(&self) -> Result<(), PassError> {
        self.scheduler.plan_clusters().await.map_err(Into::into)
    }
}

use super::assignment::{assigned_transition, assignment_row};
use super::exec_status::lose_open_attempt;
use crate::Scheduler;
use crate::actor::SchedulerMsg;
use crate::cluster::{
    Acceptance, AgingPolicy, AgingStep, AttemptMember, AttemptState, CLUSTER_HOLD_MARGIN_SECS,
    CLUSTER_RETRY_BACKOFF, ClusterSnapshot, CommittedSeat, Committing, ExecCluster, PendingCluster,
    Placement, PreparedMember, Reservation, aging_step, hide_reserved,
};
use crate::eval_split::is_split_role;
use crate::jobs::Assignment;

impl Scheduler {
    pub async fn take_placement(
        &self,
        placement: Placement,
        attempt: ClusterAttemptId,
    ) -> Option<Committing> {
        let instance = self.scoring.instance.load_full();
        self.call(|reply| SchedulerMsg::TakePlacement {
            placement,
            attempt,
            instance,
            reply,
        })
        .await
        .ok()
        .flatten()
    }

    pub async fn restore_cluster(&self, committing: Committing) {
        let seats = committing
            .seats
            .iter()
            .map(|s| (s.worker.clone(), s.key.clone()))
            .collect();
        let cluster = committing.cluster;
        if let Err(e) = self
            .call(|reply| SchedulerMsg::RestoreCluster {
                cluster,
                seats,
                reply,
            })
            .await
        {
            warn!(error = %e, "cluster restore did not reach the scheduler");
        }
    }

    pub async fn plan_clusters(self: &Arc<Self>) -> anyhow::Result<()> {
        let overdue = self.cluster.book.overdue(Instant::now()).await;
        for attempt in overdue {
            self.fail_prepare(attempt).await;
        }
        let pending = self.cluster.book.pending_verdicts().await;
        for (attempt, fate) in pending {
            if let Err(e) = self.resolve_attempt(attempt, fate).await {
                warn!(error = %e, %attempt, "resolving a cluster attempt failed; retrying");
            }
        }
        self.cluster
            .book
            .expire_resolved(Instant::now(), RESOLVED_ATTEMPT_TTL)
            .await;
        self.abort_dead_clusters().await?;

        let mut snapshot = self.cluster_snapshot().await;
        let aging = snapshot.clone();
        hide_reserved(&mut snapshot);
        let reserved = snapshot.reservation.as_ref().map(Reservation::cluster);
        let mut slots = snapshot.slots;
        let mut seated: Vec<String> = Vec::new();
        for cluster in snapshot.clusters.iter().filter(|c| Some(c.id) != reserved) {
            let placement = match crate::cluster::plan(cluster, &slots, &snapshot.scores) {
                Some(placement) => Some(placement),
                None => self.shrink_split(cluster, &slots, &snapshot.scores).await,
            };
            let Some(placement) = placement else {
                continue;
            };
            slots.retain(|s| !placement.seats.iter().any(|seat| seat.worker == s.worker));
            let workers: Vec<String> = placement.seats.iter().map(|s| s.worker.clone()).collect();
            if self.commit(placement).await {
                seated.extend(workers);
            }
        }
        let dissolved_clusters = self.dissolve_unplaced_splits().await?;
        let mut aging = aging;
        aging
            .clusters
            .retain(|c| !dissolved_clusters.contains(&c.id));
        aging.slots.retain(|s| !seated.contains(&s.worker));
        self.age(&aging).await;

        Ok(())
    }

    async fn age(&self, snapshot: &ClusterSnapshot) {
        let config = &self.db.config.scheduler;
        let policy = AgingPolicy {
            reserve_after: chrono::Duration::seconds(
                i64::try_from(config.cluster_reserve_after_secs.get()).unwrap_or(i64::MAX),
            ),
            timeout: Duration::from_secs(config.cluster_reserve_timeout_secs.get()),
        };
        let at = Instant::now();
        let step = {
            let skipped = self
                .cluster
                .reservation_timeout_skip_until_by_cluster
                .lock();
            aging_step(snapshot, &skipped, gradient_types::now(), at, &policy)
        };
        match step {
            AgingStep::Keep => {}
            AgingStep::ReservationTimedOut => {
                if let Some(held) = &snapshot.reservation {
                    info!(cluster = %held.cluster(), "cluster reservation timeout - reserve again after one aging period");
                    let until = at + policy.reserve_after.to_std().unwrap_or_default();
                    self.cluster
                        .reservation_timeout_skip_until_by_cluster
                        .lock()
                        .record_cluster_reservation_timeout_until(held.cluster(), at, until);
                    self.release_reservation(held.cluster()).await;
                }
            }
            AgingStep::Expire => {
                if let Some(held) = &snapshot.reservation {
                    info!(cluster = %held.cluster(), "cluster reservation released");
                    self.release_reservation(held.cluster()).await;
                }
            }
            AgingStep::Reserve(reservation) => {
                if let Some(held) = &snapshot.reservation
                    && held.cluster() != reservation.cluster()
                {
                    self.release_reservation(held.cluster()).await;
                }
                self.reserve(reservation).await;
            }
            AgingStep::Commit(placement) => {
                self.commit(placement).await;
            }
        }
    }

    pub(crate) async fn commit(&self, placement: Placement) -> bool {
        let attempt = ClusterAttemptId::now_v7();
        let Some(Committing { cluster, seats }) = self.take_placement(placement, attempt).await
        else {
            return false;
        };
        let cluster_id = cluster.id;
        // The book is owning the attempt from here on. A pass dropped mid-commit is leaving the
        // attempt to its deadline instead of stranding the cluster.
        self.open_attempt(attempt, cluster, &seats).await;

        let now = gradient_types::now();
        let members = {
            let connections = self.worker_connection_ids.lock();
            seats
                .iter()
                .map(|s| {
                    let connection = *connections.get(&s.worker)?;
                    Some(ClaimMember {
                        dispatch_row: assignment_row(&s.record, &s.worker, connection, now),
                        gate: match ClaimGate::from(&s.record) {
                            ClaimGate::Eval { evaluation } => ClaimGate::ClusterEval { evaluation },
                            gate => gate,
                        },
                        build_context: s.job.build_context_or_null(),
                    })
                })
                .collect::<Option<Vec<_>>>()
        };
        let Some(members) = members else {
            warn!(
                %attempt,
                "no open worker connection to a cluster member on this server instance. back off the attempt"
            );
            self.back_off(attempt).await;
            return true;
        };
        let claim = ClusterClaim {
            cluster: cluster_id,
            attempt,
            now,
            members,
        };

        match self.graph.claim_cluster(claim).await {
            Ok(true) => self.prepare(attempt, seats).await,
            Ok(false) => self.hand_back(attempt).await,
            Err(e) => {
                warn!(error = %e, %attempt, "cluster claim failed");
                self.back_off(attempt).await;
            }
        }

        true
    }

    async fn open_attempt(
        &self,
        attempt: ClusterAttemptId,
        cluster: PendingCluster,
        seats: &[CommittedSeat],
    ) {
        let timeout = self.db.config.scheduler.cluster_prepare_timeout_secs.get();
        let exec = ExecCluster::of(seats.iter().map(|s| &s.job));
        let mut roster: Vec<ClusterPeer> = seats
            .iter()
            .map(|s| ClusterPeer {
                role: s.role.clone(),
                index: s.index,
                worker: s.worker.clone(),
                zone: s.zone.clone(),
                endpoint: s.endpoint.clone(),
            })
            .collect();
        if exec.is_some() {
            roster.sort_by_key(|peer| peer.index);
        }
        let members = seats
            .iter()
            .map(|s| AttemptMember {
                job_id: s.key.clone(),
                assignment_id: s.record.assignment_id,
                worker: s.worker.clone(),
                role: s.role.clone(),
                index: s.index,
                primary: s.primary,
                accepted: false,
                report: None,
                settled: false,
            })
            .collect();
        self.cluster
            .book
            .open(
                attempt,
                AttemptState {
                    cluster: cluster.id,
                    parked: cluster,
                    members,
                    roster,
                    deadline: Instant::now() + Duration::from_secs(timeout),
                    started: false,
                    all_accepted: false,
                    verdict: None,
                    resolving: false,
                    resolution: None,
                    resolved_at: None,
                    split: seats.iter().any(|s| is_split_role(&s.role)),
                    planned: false,
                    exec,
                },
            )
            .await;
    }

    async fn hand_back(&self, attempt: ClusterAttemptId) {
        let Some(state) = self.cluster.book.take(attempt).await else {
            return;
        };
        let seats = state
            .members
            .iter()
            .map(|m| (m.worker.clone(), m.job_id.clone()))
            .collect();
        if let Err(e) = self
            .call(|reply| SchedulerMsg::DropCluster { seats, reply })
            .await
        {
            warn!(error = %e, %attempt, "cluster hand-back did not reach the scheduler");
        }
    }

    async fn back_off(&self, attempt: ClusterAttemptId) {
        let Some(state) = self.cluster.book.take(attempt).await else {
            return;
        };
        self.restore_parked(attempt, state).await;
    }

    async fn restore_parked(&self, attempt: ClusterAttemptId, state: AttemptState) {
        let seats = state
            .members
            .iter()
            .map(|m| (m.worker.clone(), m.job_id.clone()))
            .collect();
        let mut cluster = state.parked;
        cluster.not_before = Some(Instant::now() + CLUSTER_RETRY_BACKOFF);
        if let Err(e) = self
            .call(|reply| SchedulerMsg::RestoreCluster {
                cluster,
                seats,
                reply,
            })
            .await
        {
            warn!(error = %e, %attempt, "cluster restore did not reach the scheduler");
        }
    }

    async fn prepare(&self, attempt: ClusterAttemptId, seats: Vec<CommittedSeat>) {
        let timeout = self.db.config.scheduler.cluster_prepare_timeout_secs.get();
        let hold_secs = u32::try_from(timeout)
            .unwrap_or(u32::MAX)
            .saturating_add(CLUSTER_HOLD_MARGIN_SECS);
        for seat in &seats {
            let moved =
                assigned_transition(&self.db.config, &self.graph, &seat.worker, &seat.record).await;
            if !matches!(moved, Ok(true)) {
                warn!(outcome = ?moved, %attempt, "cluster member transition failed");
                self.fail_prepare(attempt).await;
                return;
            }
        }

        let mut signals = Vec::with_capacity(seats.len());
        for seat in seats {
            self.announce_assignment(&seat.worker, &seat.record);
            let membership = ClusterMembership {
                attempt: attempt.to_string(),
                role: seat.role,
                index: seat.index,
                hold_secs,
            };
            let assignment = Assignment {
                job: seat.assigned,
                ram_need: seat.job.ram_need_with(seat.record.choice.as_ref(), false),
                outputs_present: false,
                project_id: seat.job.project_id(),
                assignment_record: seat.record,
                pending: seat.job,
                input_closure_rows: Vec::new(),
                assignment_kind: crate::jobs::DispatchAction::ClaimAndAssign,
            };
            self.cluster
                .prepared
                .insert(
                    seat.key.clone(),
                    PreparedMember {
                        assignment,
                        membership,
                    },
                )
                .await;
            signals.push((
                seat.worker,
                SessionSignal::ClusterAssign { job_id: seat.key },
            ));
        }
        self.signal_workers(signals).await;
    }

    pub async fn cluster_member_accepted(&self, job_id: &str, endpoint: Option<String>) {
        if let Some(address) = &endpoint {
            self.record_guest_address(job_id, address).await;
        }
        let Acceptance::AllAccepted {
            cluster,
            attempt,
            workers,
            roster,
        } = self.cluster.book.accept(job_id, endpoint).await
        else {
            return;
        };
        match gradient_db::scheduling::cluster::start_cluster_attempt(
            &self.db.worker_db,
            cluster,
            attempt,
        )
        .await
        {
            Ok(true) => {
                let Some(decided) = self.cluster.book.mark_started(attempt).await else {
                    return;
                };
                let signals = workers
                    .into_iter()
                    .map(|w| {
                        let start = SessionSignal::StartCluster {
                            attempt: attempt.to_string(),
                            roster: roster.clone(),
                        };
                        (w, start)
                    })
                    .collect();
                self.signal_workers(signals).await;
                if let Some(fate) = decided
                    && let Err(e) = self.resolve_attempt(attempt, fate).await
                {
                    warn!(error = %e, %attempt, "resolving a cluster attempt failed; retrying");
                }
            }
            Ok(false) => self.fail_prepare(attempt).await,
            Err(e) => {
                warn!(error = %e, %attempt, "cluster start failed");
                self.fail_prepare(attempt).await;
            }
        }
    }

    async fn record_guest_address(&self, job_id: &str, address: &str) {
        let Some(exec_job) = exec_job_of_key(job_id) else {
            return;
        };
        let db = &self.db.worker_db;
        let recorded = match attempts::open_of_job(db, exec_job).await {
            Ok(Some(open)) => attempts::set_guest_address(db, open.id, address).await,
            Ok(None) => Ok(()),
            Err(e) => Err(e),
        };
        if let Err(e) = recorded {
            warn!(error = %e, %job_id, "recording the guest address of an exec node failed");
        }
    }

    pub async fn cluster_member_released(&self, job_id: &str) -> bool {
        let Some(attempt) = self.cluster.book.preparing(job_id).await else {
            return false;
        };
        if self.is_aborting(job_id).await {
            return false;
        }
        self.fail_prepare(attempt).await;

        true
    }

    pub async fn cluster_member_rejected(&self, job_id: &str) -> bool {
        let Some(attempt) = self.cluster.book.attempt_of(job_id).await else {
            return false;
        };
        self.fail_prepare(attempt).await;

        true
    }

    pub async fn fail_prepare(&self, attempt: ClusterAttemptId) {
        let Some(state) = self.cluster.book.take(attempt).await else {
            return;
        };
        let closed_attempt_here = match gradient_db::scheduling::cluster::fail_prepare_attempt(
            &self.db.worker_db,
            state.cluster,
            attempt,
        )
        .await
        {
            Ok(closed) => closed,
            Err(e) => {
                // An open attempt is blocking every later claim of the cluster. Keeping it owned and
                // overdue is letting the next pass retry the close.
                warn!(error = %e, %attempt, "prepare-failed attempt left open; retrying");
                let mut state = state;
                state.started = false;
                state.all_accepted = false;
                self.cluster.book.open(attempt, state).await;
                return;
            }
        };

        let job_ids: Vec<String> = state.members.iter().map(|m| m.job_id.clone()).collect();
        self.cluster.prepared.forget(&job_ids).await;
        if closed_attempt_here {
            let build_keys_to_requeue: Vec<String> = job_ids
                .iter()
                .filter(|key| shared_build_of_key(key).is_some())
                .cloned()
                .collect();
            crate::build::requeue_closed_keys(
                &self.db,
                &self.graph,
                &build_keys_to_requeue,
                &Default::default(),
                gradient_graph::OrphanCause::ClusterAttemptEnded,
            )
            .await;
        }
        let mut signals = Vec::with_capacity(state.members.len());
        for m in &state.members {
            let abort = SessionSignal::AbortCluster {
                attempt: attempt.to_string(),
                reason: "cluster prepare failed".into(),
            };
            signals.push((m.worker.clone(), abort));
        }
        self.signal_workers(signals).await;
        if state.exec.is_some() {
            self.drop_exec_attempt(attempt, &state).await;
        } else {
            self.restore_parked(attempt, state).await;
        }
    }

    async fn drop_exec_attempt(&self, attempt: ClusterAttemptId, state: &AttemptState) {
        let seats = state
            .members
            .iter()
            .map(|m| (m.worker.clone(), m.job_id.clone()))
            .collect();
        if let Err(e) = self
            .call(|reply| SchedulerMsg::DropCluster { seats, reply })
            .await
        {
            warn!(error = %e, %attempt, "dropping an exec cluster attempt did not reach the scheduler");
        }
        for exec_job in state
            .members
            .iter()
            .filter_map(|m| exec_job_of_key(&m.job_id))
        {
            lose_open_attempt(
                &self.db,
                &self.graph,
                exec_job,
                gradient_graph::OrphanCause::ClusterAttemptEnded,
            )
            .await;
        }
    }

    pub async fn forward_cluster_signal(
        &self,
        from_worker: &str,
        attempt: &str,
        to: Option<ClusterAddress>,
        payload: Vec<u8>,
    ) {
        let Ok(attempt_id) = attempt.parse::<ClusterAttemptId>() else {
            return;
        };
        let Some(route) = self
            .cluster
            .book
            .route(attempt_id, from_worker, to.as_ref())
            .await
        else {
            debug!(%from_worker, %attempt, "cluster signal dropped");
            return;
        };
        let signals = route
            .workers
            .into_iter()
            .map(|w| {
                let signal = SessionSignal::ClusterSignal {
                    attempt: attempt.to_owned(),
                    from: route.from.clone(),
                    payload: payload.clone(),
                };
                (w, signal)
            })
            .collect();
        self.signal_workers(signals).await;
    }

    pub(crate) async fn signal_workers(&self, signals: Vec<(String, SessionSignal)>) {
        if let Err(e) = self
            .call(|reply| SchedulerMsg::SignalWorkers { signals, reply })
            .await
        {
            warn!(error = %e, "cluster signals did not reach the scheduler");
        }
    }

    pub async fn reserve(&self, reservation: crate::cluster::Reservation) -> bool {
        self.call(|reply| SchedulerMsg::Reserve { reservation, reply })
            .await
            .unwrap_or(false)
    }

    pub async fn release_reservation(&self, cluster: gradient_types::ids::ClusterJobId) {
        let _ = self
            .cast(SchedulerMsg::ReleaseReservation { cluster })
            .await;
    }

    pub async fn reservation(&self) -> Option<crate::cluster::Reservation> {
        self.call(|reply| SchedulerMsg::Reservation { reply })
            .await
            .ok()
            .flatten()
    }

    async fn abort_dead_clusters(&self) -> anyhow::Result<()> {
        for cluster in
            gradient_db::scheduling::cluster::abort_dead_queued_clusters(&self.db.worker_db).await?
        {
            let dropped = self
                .call(|reply| SchedulerMsg::DropWaiting { cluster, reply })
                .await?;
            let Some(waiting) = dropped else {
                continue;
            };
            let failure = crate::cluster::Failure {
                error: "a member of its cluster job can no longer run".into(),
                kind: gradient_wire::types::BuildFailureKind::Aborted,
                missing_paths: Vec::new(),
            };
            for job in waiting.members.into_iter().filter_map(|m| m.job) {
                if let Err(e) = self.settle_failed(job, &failure, None).await {
                    warn!(error = %e, %cluster, "settling a member of an aborted cluster failed");
                }
            }
        }

        Ok(())
    }

    async fn dissolve_unplaced_splits(&self) -> anyhow::Result<Vec<ClusterJobId>> {
        let dissolved = gradient_db::scheduling::cluster::dissolve_unplaced_clusters(
            &self.db.worker_db,
            self.db.server_instance_id,
        )
        .await?;
        self.forget_dissolved(&dissolved).await;

        Ok(dissolved)
    }

    pub(crate) async fn forget_dissolved(&self, dissolved: &[ClusterJobId]) {
        if dissolved.is_empty() {
            return;
        }

        for &cluster in dissolved {
            info!(%cluster, "split cluster dissolved; its evaluation runs on one worker");
            let _ = self
                .call(|reply| SchedulerMsg::DropWaiting { cluster, reply })
                .await;
        }

        self.db.wake.eval_assign.notify_one();
    }

    async fn is_aborting(&self, job_id: &str) -> bool {
        let job_id = job_id.to_owned();
        self.call(|reply| SchedulerMsg::IsAborting { job_id, reply })
            .await
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{ExecAssignment, PendingJob};
    use gradient_types::exec::ExecSpec;
    use gradient_types::ids::{ExecJobAttemptId, ProjectId};

    fn seat(retries_left: u32, retries_cap: u32) -> PendingJob {
        let mut job = crate::test_jobs::exec_job(ExecSpec {
            nodes: 2,
            ..ExecSpec::default()
        });
        job.retries_left = retries_left;
        job.assignment = Some(ExecAssignment {
            exec_job: job.exec_job,
            attempt: ExecJobAttemptId::now_v7(),
            number: 1,
            retries_cap,
            token_hash: String::new(),
            token_expires_at: gradient_types::now(),
            master_port: Some(29500),
        });
        PendingJob::Exec(Box::new(job))
    }

    #[test]
    fn the_lowest_clamped_retry_count_decides_a_restart() {
        let seats = [seat(3, 5), seat(3, 1)];
        assert_eq!(
            ExecCluster::of(&seats),
            Some(ExecCluster {
                keep_running: false,
                retries_left: 1
            })
        );

        let eval = PendingJob::Eval(crate::test_jobs::eval_job(ProjectId::now_v7()));
        assert_eq!(ExecCluster::of(&[seat(3, 5), eval]), None);
    }
}
