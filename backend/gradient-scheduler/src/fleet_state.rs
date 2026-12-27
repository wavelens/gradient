/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Other server instances read this state for their fleet views. It can lag behind by up to one write period.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use gradient_db::worker_connection::{
    load_other_instance_connection_states, write_live_state_to_worker_row,
};
use gradient_entity::ids::ServerInstanceId;
use gradient_pool::WorkerInfo;
use gradient_util::supervision::{Pass, PassError};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::Scheduler;
use crate::actor::SchedulerMsg;
use crate::jobs::BoardActiveJob;
use crate::proxy_running_totals::RunningJob;
use crate::vm_kinds_to_workers::runnable_workers;

const WRITE_PERIOD: Duration = Duration::from_secs(5);

#[derive(Serialize, Deserialize)]
pub struct WorkerLoadAndJobs {
    pub(crate) worker: WorkerInfo,
    active_jobs: Vec<BoardActiveJob>,
    #[serde(default)]
    pub(crate) running_jobs: Vec<RunningJob>,
}

pub(crate) struct WorkerConnectionStateWrite {
    pub(crate) scheduler: Arc<Scheduler>,
}

impl Pass for WorkerConnectionStateWrite {
    const NAME: &'static str = "worker-connection-state-write";
    const BUDGET: Duration = WRITE_PERIOD;
    const RUN_AT_START: bool = true;

    fn period(&self) -> Duration {
        WRITE_PERIOD
    }

    async fn run(&self) -> Result<(), PassError> {
        let (published, synced) = tokio::join!(
            self.scheduler.publish_changed_worker_states(),
            self.scheduler.sync_other_instance_workers(),
        );
        if let (Err(_), Err(e)) = (&published, &synced) {
            warn!(error = %e, "Failed to sync the workers of the other server instances. Publishing the worker states of this instance also failed.");
        }
        published.and(synced).map_err(Into::into)
    }
}

impl Scheduler {
    pub async fn publish_changed_worker_states(&self) -> anyhow::Result<()> {
        let workers = self.board_workers().await?;
        let mut jobs_by_worker: HashMap<String, Vec<BoardActiveJob>> = HashMap::new();
        for job in self.board_active_jobs().await {
            jobs_by_worker
                .entry(job.worker_id.clone())
                .or_default()
                .push(job);
        }
        let mut running_jobs_by_worker = self
            .call(|reply| SchedulerMsg::GetRunningJobsPerWorker { reply })
            .await?;
        for worker in workers {
            let worker_id = worker.id.clone();
            let state = WorkerLoadAndJobs {
                active_jobs: jobs_by_worker.remove(&worker_id).unwrap_or_default(),
                running_jobs: running_jobs_by_worker
                    .remove(&worker_id)
                    .unwrap_or_default(),
                worker,
            };
            write_live_state_to_worker_row(
                &self.db.worker_db,
                &worker_id,
                self.db.server_instance_id,
                serde_json::to_value(&state)?,
            )
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn sync_other_instance_workers(&self) -> anyhow::Result<()> {
        let local = self.board_workers().await?;
        if !local.iter().any(|worker| worker.manages_workers) {
            return Ok(());
        }
        let states = self
            .load_other_instance_worker_states(&local)
            .await?
            .into_iter()
            .map(|(_, state)| state)
            .collect();
        self.cast(SchedulerMsg::SetOtherInstanceStates { states })
            .await
    }

    async fn load_other_instance_worker_states(
        &self,
        local: &[WorkerInfo],
    ) -> anyhow::Result<Vec<(ServerInstanceId, WorkerLoadAndJobs)>> {
        let local: HashSet<&str> = local.iter().map(|w| w.id.as_str()).collect();
        let states =
            load_other_instance_connection_states(&self.db.worker_db, self.db.server_instance_id)
                .await?;
        Ok(states
            .into_iter()
            .filter_map(
                |(server, state)| match serde_json::from_value::<WorkerLoadAndJobs>(state) {
                    Ok(state) => Some((server, state)),
                    Err(e) => {
                        warn!(error = %e, "Skipped a worker state of another server instance that this server version can't read.");
                        None
                    }
                },
            )
            .filter(|(_, state)| !local.contains(state.worker.id.as_str()))
            .collect())
    }

    async fn other_instance_worker_states(&self, local: &[WorkerInfo]) -> Vec<WorkerLoadAndJobs> {
        self.load_other_instance_worker_states(local)
            .await
            .unwrap_or_else(|e| {
                warn!(error = %e, "Failed to load the workers of the other server instances. The fleet views show only the workers of this instance.");
                Vec::new()
            })
            .into_iter()
            .map(|(_, state)| state)
            .collect()
    }

    pub async fn all_connected_workers(&self) -> anyhow::Result<Vec<WorkerInfo>> {
        Ok(self.raw_sessions_by_instance().await?.concat())
    }

    pub(crate) async fn all_job_workers(&self) -> anyhow::Result<Vec<WorkerInfo>> {
        Ok(self.workers_by_instance().await?.concat())
    }

    pub(crate) async fn workers_by_instance(&self) -> anyhow::Result<Vec<Vec<WorkerInfo>>> {
        Ok(self
            .raw_sessions_by_instance()
            .await?
            .iter()
            .map(|sessions| runnable_workers(sessions))
            .collect())
    }

    async fn raw_sessions_by_instance(&self) -> anyhow::Result<Vec<Vec<WorkerInfo>>> {
        let local = self.board_workers().await?;
        let mut others: BTreeMap<ServerInstanceId, Vec<WorkerInfo>> = BTreeMap::new();
        for (server, state) in self.load_other_instance_worker_states(&local).await? {
            others.entry(server).or_default().push(state.worker);
        }
        Ok(std::iter::once(local).chain(others.into_values()).collect())
    }

    pub async fn all_instances_workers_and_active_jobs(
        &self,
    ) -> anyhow::Result<(Vec<WorkerInfo>, Vec<BoardActiveJob>)> {
        let mut workers = self.board_workers().await?;
        let mut jobs = self.board_active_jobs().await;
        let others = self.other_instance_worker_states(&workers).await;
        for state in others {
            jobs.extend(state.active_jobs);
            workers.push(state.worker);
        }
        workers.retain(|worker| !worker.manages_workers);
        Ok((workers, jobs))
    }

    pub async fn metrics_snapshot(&self) -> anyhow::Result<(usize, usize, usize)> {
        let counts = self.counts().await?;
        let local = self.board_workers().await?;
        let others = self.other_instance_worker_states(&local).await;
        let other_active: usize = others.iter().map(|state| state.active_jobs.len()).sum();
        let other_workers = others
            .iter()
            .filter(|state| !state.worker.manages_workers)
            .count();
        Ok((
            counts.workers + other_workers,
            counts.pending,
            counts.active + other_active,
        ))
    }
}
