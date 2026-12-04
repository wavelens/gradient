/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gradient_db::exec_jobs::dispatch::started as started_exec_jobs;
use gradient_db::lookup::by_ids;
use gradient_db::maintenance::recovery::KeptAssignment;
use gradient_db::scheduling::assignment_record::{
    abandon_open_assignments, assignment_rows, eval_of_key, exec_job_of_key,
    open_single_assignments_of_disconnected_workers, open_single_assignments_of_worker,
    shared_build_of_key,
};
use gradient_db::scheduling::cluster::{
    KeptAttemptMember, list_open_multi_node_members, resolve_cluster_attempt,
};
use gradient_entity::cluster_attempt::ClusterAttemptOutcome;
use gradient_entity::cluster_job::ClusterJobStatus;
use gradient_entity::dispatched_job::Model as MDispatchedJob;
use gradient_graph::OrphanCause;
use gradient_types::*;
use gradient_wire::types::ClusterPeer;
use tracing::{info, warn};

use crate::Scheduler;
use crate::actor::SchedulerMsg;
use crate::cluster::{AttemptMember, AttemptState, ExecCluster, PendingCluster};
use crate::job_handlers::exec_status::lose_open_attempt;
use crate::jobs::{
    AwaitingReclaim, HeldReclaim, PendingJob, Reattached, RefusedAndRevokedReattachedJobs,
};

#[derive(Debug, Default)]
pub struct Reclaimed {
    pub reattached: Vec<Reattached>,
    pub unknown: Vec<(DispatchedJobId, Option<String>)>,
}

#[derive(Default)]
struct RowJobs {
    jobs: HashMap<String, PendingJob>,
    live: HashSet<String>,
}

#[derive(Default)]
struct SettledRows {
    restored: Vec<Reattached>,
    live: Vec<MDispatchedJob>,
    finished: Vec<MDispatchedJob>,
}

impl Scheduler {
    pub async fn expect_reclaims(
        &self,
        kept: Vec<KeptAssignment>,
        kept_attempt_members: Vec<KeptAttemptMember>,
    ) {
        let deadline = self.reclaim_deadline();
        let mut held: Vec<(String, AwaitingReclaim)> = kept
            .into_iter()
            .map(|k| awaiting_job(k.job_key, k.worker_id, k.assignment_id, deadline))
            .collect();
        held.extend(
            self.restore_open_attempts(kept_attempt_members, deadline)
                .await,
        );
        self.expected_reclaims.lock().extend(held);
    }

    pub(crate) async fn held_for_new_core(&self) -> Vec<(String, AwaitingReclaim)> {
        let mut kept = std::mem::take(&mut *self.expected_reclaims.lock());
        let respawn = self.core.borrow().is_some();
        if !respawn {
            return kept;
        }
        let deadline = self.reclaim_deadline();
        kept.extend(self.reclaim_undecided_attempts(deadline).await);
        let rows = match open_single_assignments_of_disconnected_workers(&self.db.worker_db).await {
            Ok(rows) => rows,
            Err(e) => {
                warn!(error = %e, "reading the held rows for the new scheduler core failed");
                return kept;
            }
        };
        let known: HashSet<DispatchedJobId> = kept.iter().map(|(_, k)| k.assignment_id).collect();
        kept.extend(
            rows.into_iter()
                .filter(|(id, _, _)| !known.contains(id))
                .map(|(assignment_id, job_key, worker_id)| {
                    awaiting_job(job_key, worker_id, assignment_id, deadline)
                }),
        );
        kept
    }

    fn reclaim_deadline(&self) -> Instant {
        Instant::now() + Duration::from_secs(self.db.config.proto.assignment_reclaim_grace_secs)
    }

    async fn restore_open_attempts(
        &self,
        rows: Vec<KeptAttemptMember>,
        deadline: Instant,
    ) -> Vec<(String, AwaitingReclaim)> {
        let attempts = group_members_by_attempt(rows);
        let loaded = match self.load_open_attempt_jobs(&attempts).await {
            Ok(loaded) => loaded,
            Err(e) => {
                warn!(error = %e, "loading the running multi-node jobs failed");
                for (attempt, members) in &attempts {
                    self.close_unrecoverable_multinode_attempt(*attempt, members)
                        .await;
                }
                return Vec::new();
            }
        };
        let mut held = Vec::new();
        for (attempt, members, jobs) in loaded {
            self.cluster
                .book
                .open(attempt, rebuild_attempt_state(&members, &jobs))
                .await;
            held.extend(held_members(attempt, members, jobs, deadline));
        }
        held
    }

    async fn reclaim_undecided_attempts(
        &self,
        deadline: Instant,
    ) -> Vec<(String, AwaitingReclaim)> {
        let undecided = self.cluster.book.unsettled_multi_node_attempts().await;
        if undecided.is_empty() {
            return Vec::new();
        }
        let rows = match list_open_multi_node_members(&self.db.worker_db).await {
            Ok(rows) => rows,
            Err(e) => {
                warn!(error = %e, "reading the running multi-node jobs failed");
                return Vec::new();
            }
        };
        let attempts = group_members_by_attempt(
            rows.into_iter()
                .filter(|row| undecided.contains(&row.attempt))
                .collect(),
        );
        match self.load_open_attempt_jobs(&attempts).await {
            Ok(loaded) => loaded
                .into_iter()
                .flat_map(|(attempt, members, jobs)| held_members(attempt, members, jobs, deadline))
                .collect(),
            Err(e) => {
                warn!(error = %e, "loading the running multi-node jobs failed");
                Vec::new()
            }
        }
    }

    async fn load_open_attempt_jobs(
        &self,
        attempts: &HashMap<ClusterAttemptId, Vec<KeptAttemptMember>>,
    ) -> anyhow::Result<Vec<(ClusterAttemptId, Vec<KeptAttemptMember>, Vec<PendingJob>)>> {
        let exec_ids: Vec<ExecJobId> = attempts
            .values()
            .flatten()
            .filter_map(|row| exec_job_of_key(&row.job_id))
            .collect();
        let mut jobs = self.pending_jobs_of_exec_jobs(&exec_ids).await?;
        let mut loaded = Vec::new();
        for (attempt, members) in attempts {
            let member_jobs: Option<Vec<PendingJob>> =
                members.iter().map(|m| jobs.remove(&m.job_id)).collect();
            match member_jobs {
                Some(member_jobs) => loaded.push((*attempt, members.clone(), member_jobs)),
                None => {
                    self.close_unrecoverable_multinode_attempt(*attempt, members)
                        .await
                }
            }
        }
        Ok(loaded)
    }

    async fn close_unrecoverable_multinode_attempt(
        &self,
        attempt: ClusterAttemptId,
        members: &[KeptAttemptMember],
    ) {
        warn!(%attempt, "re-queuing a running multi-node job whose members the scheduler cannot load");
        let Some(cluster) = members.first().map(|m| m.cluster_job) else {
            return;
        };
        if let Err(e) = resolve_cluster_attempt(
            &self.db.worker_db,
            cluster,
            attempt,
            ClusterAttemptOutcome::Aborted,
            gradient_db::scheduling::cluster::Requeue::OutsideBudget,
            ClusterJobStatus::Failed,
        )
        .await
        {
            warn!(error = %e, %attempt, "closing the multi-node attempt failed");
        }
        for exec_job in members.iter().filter_map(|m| exec_job_of_key(&m.job_id)) {
            lose_open_attempt(&self.db, &self.graph, exec_job).await;
        }
    }

    pub async fn reclaim_assignments(
        &self,
        worker_id: &str,
        listed: Vec<DispatchedJobId>,
    ) -> Reclaimed {
        let listed = without_repeats(listed);
        let mut held = self.reclaim_held(worker_id, &listed).await;
        self.requeue_revoked(worker_id, &std::mem::take(&mut held.revoked))
            .await;
        let rows = match assignment_rows(&self.db.worker_db, &held.unresolved).await {
            Ok(rows) => rows,
            Err(e) => return self.keep_holding(worker_id, held, e.into()).await,
        };
        let (rows, mut unknown) = classify_listed(worker_id, &held.unresolved, rows);
        let row_jobs = match self.pending_jobs_of_rows(&rows).await {
            Ok(row_jobs) => row_jobs,
            Err(e) => return self.keep_holding(worker_id, held, e).await,
        };
        let settled = settle_rows(rows, row_jobs);
        unknown.extend(self.abandon_finished(settled.finished).await);
        unknown.extend(self.requeue_live(settled.live).await);
        let restored = self
            .restore_reclaimed(worker_id, settled.restored.clone(), Vec::new())
            .await;
        let refused_ids: HashSet<DispatchedJobId> = restored
            .refused
            .iter()
            .map(|job| job.assignment_id)
            .collect();
        let job_keys_taken_back_from_worker: HashSet<String> =
            restored.revoked.into_iter().map(|(key, _)| key).collect();
        unknown.extend(
            restored
                .refused
                .into_iter()
                .map(|job| (job.assignment_id, Some(job.job_id))),
        );
        self.requeue_unlisted(worker_id, &listed).await;
        self.requeue_untracked_rows(worker_id, &listed).await;

        let mut reattached = held.reattached;
        reattached.extend(settled.restored.into_iter().filter(|job| {
            !refused_ids.contains(&job.assignment_id)
                && !job_keys_taken_back_from_worker.contains(&job.job_id)
        }));
        Reclaimed {
            reattached,
            unknown,
        }
    }

    async fn reclaim_held(&self, worker_id: &str, listed: &[DispatchedJobId]) -> HeldReclaim {
        let worker = worker_id.to_owned();
        let listed = listed.to_vec();
        self.call(|reply| SchedulerMsg::Reclaim {
            worker,
            listed: listed.clone(),
            reply,
        })
        .await
        .unwrap_or_else(|e| {
            warn!(error = %e, %worker_id, "reclaiming held jobs did not reach the scheduler");
            HeldReclaim {
                unresolved: listed,
                ..Default::default()
            }
        })
    }

    async fn keep_holding(
        &self,
        worker_id: &str,
        held: HeldReclaim,
        error: anyhow::Error,
    ) -> Reclaimed {
        warn!(error = %error, %worker_id, "reclaim left the listed rows to the reclaim grace");
        self.restore_reclaimed(worker_id, Vec::new(), held.seeded)
            .await;
        Reclaimed {
            reattached: held.reattached,
            unknown: Vec::new(),
        }
    }

    async fn pending_jobs_of_rows(&self, rows: &[MDispatchedJob]) -> anyhow::Result<RowJobs> {
        let keys: Vec<&str> = rows.iter().filter_map(|r| r.job_id.as_deref()).collect();
        let build_ids: Vec<DerivationBuildId> =
            keys.iter().filter_map(|k| shared_build_of_key(k)).collect();
        let eval_ids: Vec<EvaluationId> = keys.iter().filter_map(|k| eval_of_key(k)).collect();
        let exec_ids: Vec<ExecJobId> = keys.iter().filter_map(|k| exec_job_of_key(k)).collect();

        let builds: Vec<MDerivationBuild> =
            by_ids::<EDerivationBuild, _>(&self.db.worker_db, &build_ids)
                .await?
                .into_values()
                .filter(|b| !b.status.is_terminal())
                .collect();
        let evals: Vec<MEvaluation> = by_ids::<EEvaluation, _>(&self.db.worker_db, &eval_ids)
            .await?
            .into_values()
            .filter(|e| !e.status.is_terminal())
            .collect();

        let mut row_jobs = RowJobs::default();
        row_jobs
            .live
            .extend(builds.iter().map(|b| crate::jobs::build_job_key(b.id)));
        row_jobs
            .live
            .extend(evals.iter().map(|e| crate::jobs::eval_job_key(e.id, 0)));
        let built = crate::loops::pending_build_jobs(self, builds).await?;
        let evaluated = crate::loops::pending_eval_jobs(self, evals).await?;
        row_jobs.jobs.extend(
            built
                .into_iter()
                .map(|(key, job)| (key, PendingJob::Build(job))),
        );
        row_jobs.jobs.extend(
            evaluated
                .into_iter()
                .map(|(key, job)| (key, PendingJob::Eval(job))),
        );
        row_jobs
            .live
            .extend(exec_ids.iter().map(|id| crate::jobs::exec_job_key(*id)));
        row_jobs
            .jobs
            .extend(self.pending_jobs_of_exec_jobs(&exec_ids).await?);
        Ok(row_jobs)
    }

    async fn pending_jobs_of_exec_jobs(
        &self,
        exec_ids: &[ExecJobId],
    ) -> anyhow::Result<HashMap<String, PendingJob>> {
        let api_url = &self.db.config.server.serve_url;
        let closures = crate::loops::ProgramClosures::default();
        let mut jobs = HashMap::new();
        for row in started_exec_jobs(&self.db.worker_db, exec_ids).await? {
            let mapper = self.resolve_project_store_path_mapping(row.project).await;
            if let Some(job) =
                crate::loops::pending_exec_job(&row, api_url, &closures, mapper.as_ref())
                    .filter(|job| job.assignment.is_some())
            {
                jobs.insert(
                    crate::jobs::exec_job_key(row.job.id),
                    PendingJob::Exec(Box::new(job)),
                );
            }
        }
        Ok(jobs)
    }

    async fn abandon_finished(
        &self,
        rows: Vec<MDispatchedJob>,
    ) -> Vec<(DispatchedJobId, Option<String>)> {
        let ids: Vec<DispatchedJobId> = rows.iter().map(|r| r.id).collect();
        if let Err(e) = abandon_open_assignments(&self.db.worker_db, &ids).await {
            warn!(error = %e, "closing the rows of reclaimed jobs that no longer run failed");
        }
        rows.into_iter().map(|r| (r.id, r.job_id)).collect()
    }

    async fn requeue_live(
        &self,
        rows: Vec<MDispatchedJob>,
    ) -> Vec<(DispatchedJobId, Option<String>)> {
        let keys: Vec<String> = rows.iter().filter_map(|r| r.job_id.clone()).collect();
        if !keys.is_empty() {
            warn!(
                jobs = keys.len(),
                "re-queuing reclaimed jobs the scheduler cannot assemble"
            );
            self.requeue_keys(&keys).await;
        }
        rows.into_iter().map(|r| (r.id, r.job_id)).collect()
    }

    async fn restore_reclaimed(
        &self,
        worker_id: &str,
        reattached: Vec<Reattached>,
        hold_again: Vec<(String, AwaitingReclaim)>,
    ) -> RefusedAndRevokedReattachedJobs {
        let worker = worker_id.to_owned();
        let restored = self
            .call(|reply| SchedulerMsg::RestoreReclaimed {
                worker,
                reattached,
                hold_again,
                reply,
            })
            .await
            .unwrap_or_else(|e| {
                warn!(error = %e, %worker_id, "restoring reclaimed jobs did not reach the scheduler");
                RefusedAndRevokedReattachedJobs::default()
            });
        self.requeue_revoked(worker_id, &restored.revoked).await;
        restored
    }

    async fn requeue_revoked(&self, worker_id: &str, revoked: &[(String, PendingJob)]) {
        let mut members = Vec::new();
        let mut jobs = Vec::new();
        for (key, job) in revoked {
            if self.cluster.book.attempt_of(key).await.is_some() {
                members.push((key.clone(), job.clone()));
            } else {
                jobs.push(job.clone());
            }
        }
        self.report_lost_members(members).await;
        self.requeue_revoked_jobs(worker_id, &jobs).await;
    }

    async fn requeue_unlisted(&self, worker_id: &str, listed: &[DispatchedJobId]) {
        let worker = worker_id.to_owned();
        let listed: HashSet<DispatchedJobId> = listed.iter().copied().collect();
        let unlisted = self
            .call(|reply| SchedulerMsg::TakeUnlisted {
                worker,
                listed,
                reply,
            })
            .await
            .unwrap_or_default();
        self.requeue_held(unlisted).await;
    }

    async fn requeue_untracked_rows(&self, worker_id: &str, listed: &[DispatchedJobId]) {
        let rows = match open_single_assignments_of_worker(&self.db.worker_db, worker_id).await {
            Ok(rows) => rows,
            Err(e) => {
                warn!(error = %e, %worker_id, "reading the worker's open rows failed");
                return;
            }
        };
        let keys: Vec<String> = rows
            .into_iter()
            .filter(|(id, _)| !listed.contains(id))
            .map(|(_, key)| key)
            .collect();
        if keys.is_empty() {
            return;
        }
        let untracked = self.untracked(keys).await;
        if !untracked.is_empty() {
            info!(%worker_id, jobs = untracked.len(), "re-queuing open rows the worker no longer runs");
            self.requeue_keys(&untracked).await;
        }
    }

    async fn requeue_keys(&self, keys: &[String]) {
        crate::build::requeue_orphaned_keys(
            &self.db,
            &self.graph,
            keys,
            &HashMap::new(),
            OrphanCause::WorkerLost,
        )
        .await;
        self.build_kick.kick();
    }
}

fn awaiting_job(
    job_key: String,
    worker: String,
    assignment_id: DispatchedJobId,
    deadline: Instant,
) -> (String, AwaitingReclaim) {
    let held = AwaitingReclaim {
        worker,
        assignment_id,
        job: None,
        deadline,
        observed_peak_ram_mb: None,
        cluster_attempt_id: None,
    };
    (job_key, held)
}

fn group_members_by_attempt(
    rows: Vec<KeptAttemptMember>,
) -> HashMap<ClusterAttemptId, Vec<KeptAttemptMember>> {
    let mut attempts: HashMap<ClusterAttemptId, Vec<KeptAttemptMember>> = HashMap::new();
    for row in rows {
        attempts.entry(row.attempt).or_default().push(row);
    }
    attempts
}

fn held_members(
    attempt: ClusterAttemptId,
    members: Vec<KeptAttemptMember>,
    jobs: Vec<PendingJob>,
    deadline: Instant,
) -> Vec<(String, AwaitingReclaim)> {
    members
        .into_iter()
        .zip(jobs)
        .map(|(m, job)| {
            let (key, mut held) = awaiting_job(m.job_id, m.worker_id, m.assignment_id, deadline);
            held.job = Some(job);
            held.cluster_attempt_id = Some(attempt);
            (key, held)
        })
        .collect()
}

fn rebuild_attempt_state(members: &[KeptAttemptMember], jobs: &[PendingJob]) -> AttemptState {
    let cluster = members[0].cluster_job;
    let mut roster: Vec<ClusterPeer> = members
        .iter()
        .map(|m| ClusterPeer {
            role: m.role.clone(),
            index: m.node_index as u32,
            worker: m.worker_id.clone(),
            zone: None,
            endpoint: m.guest_address.clone(),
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
        members: members
            .iter()
            .map(|m| AttemptMember {
                job_id: m.job_id.clone(),
                assignment_id: m.assignment_id,
                worker: m.worker_id.clone(),
                role: m.role.clone(),
                index: m.node_index as u32,
                primary: m.primary,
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
        exec: ExecCluster::of(jobs),
    }
}

fn without_repeats(listed: Vec<DispatchedJobId>) -> Vec<DispatchedJobId> {
    let mut seen = HashSet::new();
    listed.into_iter().filter(|id| seen.insert(*id)).collect()
}

fn settle_rows(rows: Vec<MDispatchedJob>, mut row_jobs: RowJobs) -> SettledRows {
    let mut settled = SettledRows::default();
    for row in rows {
        let key = row.job_id.clone().unwrap_or_default();
        match row_jobs.jobs.remove(&key) {
            Some(job) => settled.restored.push(Reattached::single(key, row.id, job)),
            None if row_jobs.live.contains(&key) => settled.live.push(row),
            None => settled.finished.push(row),
        }
    }
    settled
}

pub(crate) fn classify_listed(
    worker_id: &str,
    listed: &[DispatchedJobId],
    rows: Vec<MDispatchedJob>,
) -> (Vec<MDispatchedJob>, Vec<(DispatchedJobId, Option<String>)>) {
    let mut rows: HashMap<DispatchedJobId, MDispatchedJob> =
        rows.into_iter().map(|row| (row.id, row)).collect();
    let (mut reclaim, mut unknown) = (Vec::new(), Vec::new());
    for id in listed {
        match rows.remove(id) {
            Some(row)
                if row.finished_at.is_none()
                    && row.cluster_attempt.is_none()
                    && row.worker_id == worker_id =>
            {
                reclaim.push(row)
            }
            row => unknown.push((*id, row.and_then(|r| r.job_id))),
        }
    }
    (reclaim, unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(worker: &str, open: bool) -> MDispatchedJob {
        MDispatchedJob {
            id: DispatchedJobId::now_v7(),
            worker_id: worker.into(),
            job_id: Some(format!("build:{}", DerivationBuildId::now_v7())),
            finished_at: (!open).then(now),
            ..Default::default()
        }
    }

    #[test]
    fn a_row_of_another_worker_or_a_closed_row_is_unknown() {
        let (mine, theirs, closed) = (row("w1", true), row("w2", true), row("w1", false));
        let missing = DispatchedJobId::now_v7();
        let listed = [mine.id, theirs.id, closed.id, missing];

        let (reclaim, unknown) = classify_listed(
            "w1",
            &listed,
            vec![closed.clone(), theirs.clone(), mine.clone()],
        );

        assert_eq!(reclaim, vec![mine]);
        assert_eq!(
            unknown,
            vec![
                (theirs.id, theirs.job_id),
                (closed.id, closed.job_id),
                (missing, None),
            ]
        );
    }
}
