/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use gradient_db::exec_jobs::dispatch::started as started_exec_jobs;
use gradient_db::lookup::by_ids;
use gradient_db::scheduling::assignment_record::{
    abandon_open_assignments, assignment_rows, eval_of_key, exec_job_of_key,
    move_open_jobs_to_connection, shared_build_of_key,
};
use gradient_entity::dispatched_job::{DispatchedJobOutcome, Model as MDispatchedJob};
use gradient_graph::OrphanCause;
use gradient_pool::score::RamNeed;
use gradient_types::*;
use serde::Deserialize;
use tracing::warn;

use crate::Scheduler;
use crate::actor::SchedulerMsg;
use crate::cluster::ReconnectedWorkerNode;
use crate::jobs::{
    AwaitingReclaim, HeldReclaim, PendingJob, Reattached, RefusedAndRevokedReattachedJobs,
};

#[derive(Debug, Default)]
pub struct Reclaimed {
    pub reattached: Vec<Reattached>,
    pub unknown: Vec<(DispatchedJobId, Option<String>)>,
    pub jobs_waiting_for_nodes: Vec<JobWaitingForNodes>,
    pub jobs_with_saved_builds: Vec<(String, DispatchedJobId)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobWaitingForNodes {
    pub job_id: String,
    pub attempt: ClusterAttemptId,
    pub deadline: Instant,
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
    pub async fn reclaim_assignments(
        &self,
        worker_id: &str,
        listed: Vec<DispatchedJobId>,
    ) -> Reclaimed {
        let connection = self.worker_connection_ids.lock().get(worker_id).copied();
        let (listed, unmoved) = self
            .move_dispatch_rows(worker_id, without_repeats(listed), connection)
            .await;
        let (jobs_with_saved_builds, unmoved) =
            split_assignments_by_saved_build(worker_id, unmoved);
        let (waiting_attempts, mut jobs_waiting_for_nodes, mut unknown) = self
            .mark_takeover_waiting(worker_id, connection, unmoved)
            .await;
        let held = self.reclaim_held(worker_id, &listed).await;
        self.requeue_revoked_jobs(worker_id, &held.revoked).await;
        let rows = match assignment_rows(&self.db.worker_db, &held.unresolved).await {
            Ok(rows) => rows,
            Err(e) => {
                let kept = self
                    .keep_holding(worker_id, held, unknown, jobs_waiting_for_nodes, e.into())
                    .await;
                return Reclaimed {
                    jobs_with_saved_builds,
                    ..kept
                };
            }
        };
        let (rows, unresolved_unknown) = classify_listed(worker_id, &held.unresolved, rows);
        unknown.extend(unresolved_unknown);
        let row_jobs = match self.pending_jobs_of_rows(&rows).await {
            Ok(row_jobs) => row_jobs,
            Err(e) => {
                let kept = self
                    .keep_holding(worker_id, held, unknown, jobs_waiting_for_nodes, e)
                    .await;
                return Reclaimed {
                    jobs_with_saved_builds,
                    ..kept
                };
            }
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
        unknown.extend(
            restored
                .refused
                .into_iter()
                .map(|job| (job.assignment_id, Some(job.job_id))),
        );
        self.requeue_unlisted(worker_id, &listed).await;
        if let Some(connection) = connection {
            self.requeue_unreported_dispatches(worker_id, &listed, connection)
                .await;
        }

        let mut reattached = held.reattached;
        reattached.extend(settled.restored.into_iter().filter(|job| {
            !refused_ids.contains(&job.assignment_id) && !restored.revoked.contains_job(&job.job_id)
        }));
        for attempt in waiting_attempts {
            let own = self.take_over_held_attempt(attempt, Some(worker_id)).await;
            jobs_waiting_for_nodes
                .retain(|waiting| !own.iter().any(|job| job.job_id == waiting.job_id));
            reattached.extend(own);
        }
        for job in &reattached {
            self.resend_stop_at_phase_end(worker_id, &job.job_id).await;
        }
        Reclaimed {
            reattached,
            unknown,
            jobs_waiting_for_nodes,
            jobs_with_saved_builds,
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
        unknown: Vec<(DispatchedJobId, Option<String>)>,
        jobs_waiting_for_nodes: Vec<JobWaitingForNodes>,
        error: anyhow::Error,
    ) -> Reclaimed {
        warn!(error = %error, %worker_id, "reclaim left the listed rows to the reclaim grace");
        self.restore_reclaimed(worker_id, Vec::new(), held.seeded)
            .await;
        Reclaimed {
            reattached: held.reattached,
            unknown,
            jobs_waiting_for_nodes,
            jobs_with_saved_builds: Vec::new(),
        }
    }

    async fn move_dispatch_rows(
        &self,
        worker_id: &str,
        listed: Vec<DispatchedJobId>,
        connection: Option<WorkerConnectionId>,
    ) -> (
        Vec<DispatchedJobId>,
        Vec<(DispatchedJobId, Option<MDispatchedJob>)>,
    ) {
        let moved = match connection {
            Some(connection) => {
                move_open_jobs_to_connection(&self.db.worker_db, worker_id, &listed, connection)
                    .await
                    .unwrap_or_else(|e| {
                        warn!(error = %e, %worker_id, "Failed to move the reclaimed dispatch rows to the worker's new connection. The worker stops these jobs.");
                        Vec::new()
                    })
            }
            None => Vec::new(),
        };
        let moved: HashSet<DispatchedJobId> = moved.into_iter().collect();
        let (moved, unmoved): (Vec<_>, Vec<_>) =
            listed.into_iter().partition(|id| moved.contains(id));
        if unmoved.is_empty() {
            return (moved, Vec::new());
        }
        let mut rows: HashMap<DispatchedJobId, MDispatchedJob> =
            assignment_rows(&self.db.worker_db, &unmoved)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|row| (row.id, row))
                .collect();
        let unmoved = unmoved
            .into_iter()
            .map(|id| (id, rows.remove(&id)))
            .collect();
        (moved, unmoved)
    }

    async fn mark_takeover_waiting(
        &self,
        worker_id: &str,
        connection: Option<WorkerConnectionId>,
        unmoved: Vec<(DispatchedJobId, Option<MDispatchedJob>)>,
    ) -> (
        HashSet<ClusterAttemptId>,
        Vec<JobWaitingForNodes>,
        Vec<(DispatchedJobId, Option<String>)>,
    ) {
        let deadline =
            self.held_jobs_wait_deadline(self.workers.reports(worker_id).reconnect_timeout);
        let mut waiting = HashSet::new();
        let mut keys = Vec::new();
        let mut unknown = Vec::new();
        for (id, row) in unmoved {
            let Some(row) = row else {
                unknown.push((id, None));
                continue;
            };
            let attempt = match (row.cluster_attempt, connection, row.job_id.as_deref()) {
                (Some(attempt), Some(connection), Some(key))
                    if row.finished_at.is_none()
                        && row.worker_id == worker_id
                        && exec_job_of_key(key).is_some()
                        && self.cluster.book.cluster_of(attempt).await.is_none() =>
                {
                    let node = ReconnectedWorkerNode {
                        worker: worker_id.to_owned(),
                        connection,
                        job_key: key.to_owned(),
                    };
                    let deadline = self
                        .cluster
                        .held_attempts
                        .record_attempt_row(attempt, id, node, deadline);
                    keys.push(JobWaitingForNodes {
                        job_id: key.to_owned(),
                        attempt,
                        deadline,
                    });
                    attempt
                }
                _ => {
                    unknown.push((id, row.job_id));
                    continue;
                }
            };
            waiting.insert(attempt);
        }
        (waiting, keys, unknown)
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
                .map(|(key, job)| (key, PendingJob::Compute(job))),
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

    pub(crate) async fn pending_jobs_of_exec_jobs(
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
        let ids: Vec<DispatchedJobId> = rows.iter().map(|r| r.id).collect();
        match abandon_open_assignments(&self.db.worker_db, &ids).await {
            Ok(keys) if !keys.is_empty() => {
                warn!(
                    jobs = keys.len(),
                    "re-queuing reclaimed jobs the scheduler cannot assemble"
                );
                crate::build::requeue_closed_keys(
                    &self.db,
                    &self.graph,
                    &keys,
                    &HashMap::new(),
                    OrphanCause::WorkerLost,
                )
                .await;
                self.build_kick.kick();
            }
            Ok(_) => {}
            Err(e) => {
                warn!(error = %e, "closing the rows of reclaimed jobs the scheduler cannot assemble failed")
            }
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
        self.requeue_revoked_jobs(worker_id, &restored.revoked)
            .await;
        restored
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
}

fn without_repeats(listed: Vec<DispatchedJobId>) -> Vec<DispatchedJobId> {
    let mut seen = HashSet::new();
    listed.into_iter().filter(|id| seen.insert(*id)).collect()
}

fn stored_core_count(job_context: &serde_json::Value) -> Option<u32> {
    let estimate = job_context.get("estimate")?;
    estimate.get("core_count_reason")?;
    u32::try_from(estimate.get("cores")?.as_u64()?).ok()
}

fn stored_ram_need(job_context: &serde_json::Value) -> Option<RamNeed> {
    let ram_need = job_context.get("estimate")?.get("ram_need")?;
    RamNeed::deserialize(ram_need).ok()
}

type ListedRow = (DispatchedJobId, Option<MDispatchedJob>);

fn split_assignments_by_saved_build(
    worker_id: &str,
    listed: Vec<ListedRow>,
) -> (Vec<(String, DispatchedJobId)>, Vec<ListedRow>) {
    let mut saved = Vec::new();
    let mut rest = Vec::new();
    for (id, row) in listed {
        let saved_job = row
            .as_ref()
            .filter(|row| {
                row.worker_id == worker_id
                    && row.cluster_attempt.is_none()
                    && row.outcome == Some(DispatchedJobOutcome::Completed)
                    && row.worker_elapsed_ms.is_none()
            })
            .and_then(|row| row.job_id.clone())
            .filter(|job_id| shared_build_of_key(job_id).is_some());
        match saved_job {
            Some(job_id) => saved.push((job_id, id)),
            None => rest.push((id, row)),
        }
    }
    (saved, rest)
}

fn settle_rows(rows: Vec<MDispatchedJob>, mut row_jobs: RowJobs) -> SettledRows {
    let mut settled = SettledRows::default();
    for row in rows {
        let key = row.job_id.clone().unwrap_or_default();
        match row_jobs.jobs.remove(&key) {
            Some(mut job) => {
                if let PendingJob::Compute(build) = &mut job {
                    build.job.build.build_cores = stored_core_count(&row.job_context);
                    build.build_ram = stored_ram_need(&row.job_context);
                }
                settled.restored.push(Reattached::single(key, row.id, job));
            }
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

    #[test]
    fn running_build_keeps_core_count_and_ram_need_after_restart() {
        use gradient_pool::estimate::cores::CoreCountReason;

        for (core_count_reason, expected, ram_need) in [
            (
                Some(CoreCountReason::FitsFreeRam),
                Some(48),
                Some(RamNeed::Predicted(4_260)),
            ),
            (None, None, Some(RamNeed::Unmeasured)),
            (None, None, None),
        ] {
            let estimate = crate::views::EstimateView {
                own_samples: 3,
                cores: 48,
                ram_mb: Some(900),
                build_ms: None,
                output_nar_bytes: None,
                core_count_reason,
                ram_need,
            };
            let mut stored = row("w1", true);
            stored.job_context = serde_json::json!({ "estimate": estimate });
            let key = stored.job_id.clone().expect("the row has a job");
            let build = crate::test_jobs::build_job(
                EvaluationId::now_v7(),
                ProjectId::now_v7(),
                DerivationBuildId::now_v7(),
            );
            let row_jobs = RowJobs {
                jobs: HashMap::from([(key, PendingJob::Compute(build))]),
                ..Default::default()
            };

            let settled = settle_rows(vec![stored], row_jobs);

            let PendingJob::Compute(build) = &settled.restored[0].job else {
                panic!("the row belongs to a build");
            };
            assert_eq!(build.job.build.build_cores, expected);
            assert_eq!(build.build_ram, ram_need);
        }
    }
}
