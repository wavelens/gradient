/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! A server restart left the nodes of a multi-node job running. All node workers reconnect to the
//! same server instance within the reclaim grace period. That server instance can then take over
//! the job. The job can continue to run.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use gradient_db::scheduling::assignment_record::exec_job_of_key;
use gradient_db::scheduling::cluster::{
    CloseDispatchRowsOutcome, ClusterRecovery, HeldAttemptNode, ReconnectedNode, TakeOverOutcome,
    close_held_dispatches_for_reconnecting_workers, reassign_held_dispatches,
};
use gradient_graph::OrphanCause;
use gradient_pool::session_port::SessionSignal;
use gradient_types::ids::{ClusterAttemptId, DispatchedJobId, ExecJobId, WorkerConnectionId};
use gradient_types::now;
use gradient_util::sync::Mutex;
use gradient_wire::types::ClusterPeer;
use tracing::warn;

use super::{AttemptMember, AttemptState, ExecCluster, PendingCluster};
use crate::Scheduler;
use crate::actor::SchedulerMsg;
use crate::jobs::{LostMember, PendingJob, Reattached, RefusedAndRevokedReattachedJobs};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconnectedWorkerNode {
    pub worker: String,
    pub connection: WorkerConnectionId,
    pub job_key: String,
}

#[derive(Debug, Clone)]
pub struct AttemptReconnectWait {
    pub deadline: Instant,
    pub reported: HashMap<DispatchedJobId, ReconnectedWorkerNode>,
}

#[derive(Clone, Default)]
pub struct HeldAttempts(Arc<Mutex<HashMap<ClusterAttemptId, AttemptReconnectWait>>>);

impl HeldAttempts {
    pub fn record_attempt_row(
        &self,
        attempt: ClusterAttemptId,
        assignment_id: DispatchedJobId,
        node: ReconnectedWorkerNode,
        deadline: Instant,
    ) -> Instant {
        let mut waits = self.0.lock();
        let wait = waits
            .entry(attempt)
            .or_insert_with(|| AttemptReconnectWait {
                deadline,
                reported: HashMap::new(),
            });
        wait.reported.insert(assignment_id, node);
        wait.deadline
    }

    pub fn reported_node_rows(
        &self,
        attempt: ClusterAttemptId,
    ) -> Option<HashMap<DispatchedJobId, ReconnectedWorkerNode>> {
        self.0
            .lock()
            .get(&attempt)
            .map(|wait| wait.reported.clone())
    }

    pub fn take_reported_rows(&self, attempt: ClusterAttemptId) -> Option<AttemptReconnectWait> {
        self.0.lock().remove(&attempt)
    }

    pub fn waiting_attempts(&self) -> Vec<ClusterAttemptId> {
        self.0.lock().keys().copied().collect()
    }

    pub fn take_expired(&self, now: Instant) -> Vec<AttemptReconnectWait> {
        let mut waits = self.0.lock();
        let expired: Vec<ClusterAttemptId> = waits
            .iter()
            .filter(|(_, wait)| wait.deadline <= now)
            .map(|(attempt, _)| *attempt)
            .collect();
        expired
            .into_iter()
            .filter_map(|attempt| waits.remove(&attempt))
            .collect()
    }
}

#[derive(Clone, Default)]
pub struct TakenOverJobs(Arc<Mutex<HashMap<String, Reattached>>>);

impl TakenOverJobs {
    pub fn insert(&self, job: Reattached) {
        self.0.lock().insert(job.job_id.clone(), job);
    }

    pub async fn take(&self, job_id: &str) -> Option<Reattached> {
        self.0.lock().remove(job_id)
    }
}

impl Scheduler {
    pub(crate) async fn take_over_held_attempt(
        &self,
        attempt: ClusterAttemptId,
        reclaiming: Option<&str>,
    ) -> Vec<Reattached> {
        match self.move_reconnected_attempt(attempt).await {
            Some(outcome) => self.apply_attempt_move(attempt, outcome, reclaiming).await,
            None => Vec::new(),
        }
    }

    pub(crate) async fn move_reconnected_attempt(
        &self,
        attempt: ClusterAttemptId,
    ) -> Option<TakeOverOutcome<PendingJob>> {
        let reported = self.cluster.held_attempts.reported_node_rows(attempt)?;
        let current: Vec<(DispatchedJobId, ReconnectedWorkerNode)> = {
            let connections = self.worker_connection_ids.lock();
            reported
                .into_iter()
                .filter(|(_, node)| connections.get(&node.worker) == Some(&node.connection))
                .collect()
        };
        let exec_ids: Vec<ExecJobId> = current
            .iter()
            .filter_map(|(_, node)| exec_job_of_key(&node.job_key))
            .collect();
        let mut loaded = match self.pending_jobs_of_exec_jobs(&exec_ids).await {
            Ok(loaded) => loaded,
            Err(e) => {
                warn!(error = %e, %attempt, "This server failed to load the node job of a multi-node job. The next sweep retries.");
                return None;
            }
        };
        let current: HashMap<DispatchedJobId, ReconnectedNode<PendingJob>> = current
            .into_iter()
            .map(|(id, node)| {
                let reconnected = ReconnectedNode {
                    connection: node.connection,
                    loaded_job: loaded.remove(&node.job_key),
                };
                (id, reconnected)
            })
            .collect();
        reassign_held_dispatches(
            &self.db.worker_db,
            attempt,
            self.db.server_instance_id,
            current,
        )
        .await
        .inspect_err(|e| warn!(error = %e, %attempt, "This server failed to move the multi-node job. The next sweep can try again."))
        .ok()
    }

    pub(crate) async fn apply_attempt_move(
        &self,
        attempt: ClusterAttemptId,
        outcome: TakeOverOutcome<PendingJob>,
        reclaiming: Option<&str>,
    ) -> Vec<Reattached> {
        match outcome {
            TakeOverOutcome::Waiting => Vec::new(),
            TakeOverOutcome::AlreadyClosed => {
                self.abort_reconnected_nodes(attempt).await;
                Vec::new()
            }
            TakeOverOutcome::Closed(recovery) => {
                self.requeue_closed_attempt(attempt, recovery).await;
                Vec::new()
            }
            TakeOverOutcome::Moved(nodes) => {
                if self
                    .cluster
                    .held_attempts
                    .take_reported_rows(attempt)
                    .is_some()
                {
                    self.restore_attempt_nodes(attempt, nodes, reclaiming).await
                } else {
                    self.reopen_attempt_for_retry(attempt, nodes).await;
                    Vec::new()
                }
            }
        }
    }

    pub(crate) async fn retry_take_overs_abort_expired_nodes(&self, now: Instant) {
        for attempt in self.cluster.held_attempts.waiting_attempts() {
            self.take_over_held_attempt(attempt, None).await;
        }
        let expired = self.cluster.held_attempts.take_expired(now);
        self.signal_workers(expired.into_iter().flat_map(abort_signals).collect())
            .await;
    }

    pub async fn abort_reconnecting_attempt(&self, attempt: ClusterAttemptId) {
        match close_held_dispatches_for_reconnecting_workers(&self.db.worker_db, attempt).await {
            Ok(CloseDispatchRowsOutcome::Closed(recovery)) => {
                self.requeue_closed_attempt(attempt, recovery).await
            }
            Ok(CloseDispatchRowsOutcome::AlreadyClosed) => {
                self.abort_reconnected_nodes(attempt).await
            }
            Ok(CloseDispatchRowsOutcome::OwnedByLiveInstance) => {}
            Err(e) => {
                warn!(error = %e, %attempt, "The database rejected a close request for a multi-node job. The server aborted the nodes anyway. Dispatch rows stay open until the end of reclaim grace.");
                self.abort_reconnected_nodes(attempt).await;
            }
        }
    }

    async fn requeue_closed_attempt(&self, attempt: ClusterAttemptId, recovery: ClusterRecovery) {
        crate::build::requeue_closed_keys(
            &self.db,
            &self.graph,
            &recovery.job_keys_to_requeue,
            &Default::default(),
            OrphanCause::ClusterAttemptEnded,
        )
        .await;
        self.build_kick.kick();
        self.abort_reconnected_nodes(attempt).await;
    }

    async fn abort_reconnected_nodes(&self, attempt: ClusterAttemptId) {
        let Some(wait) = self.cluster.held_attempts.take_reported_rows(attempt) else {
            return;
        };
        self.signal_workers(abort_signals(wait)).await;
    }

    pub async fn release_lost_member(&self, worker_id: &str, node: Reattached) {
        let Some(attempt) = node.cluster else {
            return;
        };
        let released = self
            .call(|reply| SchedulerMsg::Release {
                worker: worker_id.to_owned(),
                job_id: node.job_id.clone(),
                job_succeeded: false,
                reply,
            })
            .await;
        if let Err(e) = released {
            warn!(error = %e, job_id = %node.job_id, "This server failed to release a lost multi-node job's node from its worker.");
        }
        self.report_lost_members(vec![LostMember {
            attempt,
            assignment_id: node.assignment_id,
            key: node.job_id,
            job: node.job,
        }])
        .await;
    }

    /// The server aborted the nodes during the move of the attempt to this server (the wait timed
    /// out or the close of the attempt failed). All nodes report lost, so the job can retry and not
    /// end as aborted on an abort report from a node.
    async fn reopen_attempt_for_retry(
        &self,
        attempt: ClusterAttemptId,
        nodes: Vec<(HeldAttemptNode, PendingJob)>,
    ) {
        self.cluster
            .book
            .open(attempt, attempt_state_from_node_rows(&nodes))
            .await;
        let lost = nodes
            .into_iter()
            .map(|(node, job)| LostMember {
                attempt,
                assignment_id: node.assignment_id,
                key: node.job_id,
                job,
            })
            .collect();
        self.report_lost_members(lost).await;
    }

    async fn restore_attempt_nodes(
        &self,
        attempt: ClusterAttemptId,
        nodes: Vec<(HeldAttemptNode, PendingJob)>,
        reclaiming: Option<&str>,
    ) -> Vec<Reattached> {
        self.cluster
            .book
            .open(attempt, attempt_state_from_node_rows(&nodes))
            .await;

        let mut own = Vec::new();
        let mut lost = Vec::new();
        let mut signals = Vec::new();
        for (node, job) in nodes {
            let reattached = Reattached {
                job_id: node.job_id.clone(),
                assignment_id: node.assignment_id,
                job,
                cluster: Some(attempt),
            };
            let worker = node.worker_id.clone();
            let restored = self
                .call(|reply| SchedulerMsg::RestoreReclaimed {
                    worker: worker.clone(),
                    reattached: vec![reattached.clone()],
                    hold_again: Vec::new(),
                    reply,
                })
                .await
                .unwrap_or_else(|_| RefusedAndRevokedReattachedJobs {
                    refused: vec![reattached.clone()],
                    revoked: Vec::new(),
                });
            if !restored.refused.is_empty() || !restored.revoked.is_empty() {
                lost.push(LostMember {
                    attempt,
                    assignment_id: reattached.assignment_id,
                    key: reattached.job_id,
                    job: reattached.job,
                });
            } else if reclaiming == Some(worker.as_str()) {
                own.push(reattached);
            } else {
                signals.push((
                    worker,
                    SessionSignal::TakeOverCluster {
                        job_id: reattached.job_id.clone(),
                    },
                ));
                self.cluster.taken_over.insert(reattached);
            }
        }
        self.signal_workers(signals).await;
        self.report_lost_members(lost).await;
        own
    }
}

fn abort_signal(job_id: &str) -> SessionSignal {
    SessionSignal::Abort {
        job_id: job_id.to_owned(),
        reason: "This server did not resume the multi-node job after the restart.".into(),
    }
}

fn abort_signals(wait: AttemptReconnectWait) -> Vec<(String, SessionSignal)> {
    wait.reported
        .into_values()
        .map(|node| {
            let signal = abort_signal(&node.job_key);
            (node.worker, signal)
        })
        .collect()
}

fn attempt_state_from_node_rows(nodes: &[(HeldAttemptNode, PendingJob)]) -> AttemptState {
    let cluster = nodes[0].0.cluster_job;
    let mut roster: Vec<ClusterPeer> = nodes
        .iter()
        .map(|(node, _)| ClusterPeer {
            role: node.role.clone(),
            index: node.node_index as u32,
            worker: node.worker_id.clone(),
            zone: None,
            endpoint: node.guest_address.clone(),
        })
        .collect();
    roster.sort_by_key(|peer| peer.index);
    AttemptState {
        cluster,
        parked: PendingCluster {
            id: cluster,
            same_zone: false,
            queued_at: now(),
            startable_since: None,
            expected: 0,
            members: Vec::new(),
            not_before: None,
        },
        members: nodes
            .iter()
            .map(|(node, _)| AttemptMember {
                job_id: node.job_id.clone(),
                assignment_id: node.assignment_id,
                worker: node.worker_id.clone(),
                role: node.role.clone(),
                index: node.node_index as u32,
                primary: node.primary,
                accepted: true,
                report: None,
                settled: false,
            })
            .collect(),
        roster,
        deadline: Instant::now(),
        started: true,
        all_accepted: true,
        verdict: None,
        resolving: false,
        resolution: None,
        resolved_at: None,
        split: false,
        planned: false,
        exec: ExecCluster::of(nodes.iter().map(|(_, job)| job)),
    }
}
