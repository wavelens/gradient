/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;
use std::time::Duration;

use gradient_db::cross_instance_worker_commands::{
    clear_abort_request_if_time_matches, clear_access_recheck_if_requested_time_matches,
    clear_keep_vm_running_request_after_send, clear_stop_after_phase_request_if_time_matches,
    list_local_dispatches_with_stop_after_phase_requested,
    list_local_jobs_pending_keep_vm_running_change, list_open_abort_requests_for_local_dispatches,
    list_open_access_recheck_requests, load_drained_worker_ids,
};
use gradient_db::notifications::{NotifyChannel, notify_channel};
use gradient_db::proxy_added_workers;
use gradient_db::scheduling::assignment_record::exec_job_of_key;
use gradient_util::supervision::{Pass, PassError};
use tokio::sync::Notify;
use tracing::{info, warn};

use crate::Scheduler;
use crate::actor::SchedulerMsg;
use crate::drained_workers::contains_worker_or_proxy;

const APPLY_PERIOD: Duration = Duration::from_secs(5);

pub(crate) struct WorkerCommandApply {
    pub(crate) scheduler: Arc<Scheduler>,
}

impl Pass for WorkerCommandApply {
    const NAME: &'static str = "worker-command-apply";
    const BUDGET: Duration = APPLY_PERIOD;
    const RUN_AT_START: bool = true;

    fn period(&self) -> Duration {
        APPLY_PERIOD
    }

    fn wake(&self) -> Option<Arc<Notify>> {
        Some(
            self.scheduler
                .db
                .wake
                .postgres_notify
                .subscribe(NotifyChannel::WorkerControlChange),
        )
    }

    async fn run(&self) -> Result<(), PassError> {
        self.scheduler
            .apply_worker_commands()
            .await
            .map_err(Into::into)
    }
}

impl Scheduler {
    pub async fn apply_worker_commands(&self) -> anyhow::Result<()> {
        let results = [
            self.apply_abort_requests().await,
            self.apply_stop_after_phase_requests().await,
            self.apply_keep_vm_running_requests().await,
            self.apply_access_recheck_requests().await,
            self.remove_inactive_proxy_workers().await,
            self.requeue_jobs_for_removed_workers().await,
            self.sync_worker_drain_state().await,
        ];
        results.into_iter().collect()
    }

    async fn apply_abort_requests(&self) -> anyhow::Result<()> {
        let db = &self.db.worker_db;
        let requests =
            list_open_abort_requests_for_local_dispatches(db, self.db.server_instance_id).await?;
        if requests.is_empty() {
            return Ok(());
        }
        let job_ids = requests
            .iter()
            .filter_map(|(_, job_id, _)| job_id.clone())
            .collect();
        let canceled = self
            .call(|reply| SchedulerMsg::CancelJobs { job_ids, reply })
            .await?;
        self.abort_dropped_dispatches(&canceled.removed_member_dispatches)
            .await;
        for (worker_id, job_id) in canceled.aborted_worker_jobs {
            info!(%worker_id, %job_id, "sent AbortJob to worker");
        }
        let mut outcome = Ok(());
        for (dispatch, _, requested_at) in requests {
            if let Err(e) = clear_abort_request_if_time_matches(db, dispatch, requested_at).await {
                outcome = outcome.and(Err(e));
            }
        }
        Ok(outcome?)
    }

    async fn apply_stop_after_phase_requests(&self) -> anyhow::Result<()> {
        let db = &self.db.worker_db;
        let mut outcome = Ok(());
        for (dispatch, job_key, requested_at) in
            list_local_dispatches_with_stop_after_phase_requested(db, self.db.server_instance_id)
                .await?
        {
            if let Some(job) = job_key.as_deref().and_then(exec_job_of_key) {
                outcome = outcome.and(self.stop_exec_jobs(&[job]).await);
            }
            outcome = outcome.and(
                clear_stop_after_phase_request_if_time_matches(db, dispatch, requested_at)
                    .await
                    .map_err(Into::into),
            );
        }
        outcome
    }

    async fn apply_keep_vm_running_requests(&self) -> anyhow::Result<()> {
        let db = &self.db.worker_db;
        let mut outcome = Ok(());
        for (dispatch, job_key, requested_at) in
            list_local_jobs_pending_keep_vm_running_change(db, self.db.server_instance_id).await?
        {
            let sent = match job_key.as_deref().and_then(exec_job_of_key) {
                Some(job) => self.send_stored_keep_vm_running(job).await,
                None => Ok(()),
            };
            let applied = match sent {
                Ok(()) => clear_keep_vm_running_request_after_send(db, dispatch, requested_at)
                    .await
                    .map_err(Into::into),
                Err(e) => Err(e),
            };
            outcome = outcome.and(applied);
        }
        outcome
    }

    async fn apply_access_recheck_requests(&self) -> anyhow::Result<()> {
        let db = &self.db.worker_db;
        let mut outcome = Ok(());
        for (connection, worker, requested_at) in
            list_open_access_recheck_requests(db, self.db.server_instance_id).await?
        {
            let applied = match self.cast(SchedulerMsg::Reauth { worker }).await {
                Ok(()) => {
                    clear_access_recheck_if_requested_time_matches(db, connection, requested_at)
                        .await
                        .map_err(Into::into)
                }
                Err(e) => Err(e),
            };
            outcome = outcome.and(applied);
        }
        outcome
    }

    async fn remove_inactive_proxy_workers(&self) -> anyhow::Result<()> {
        let removed = proxy_added_workers::remove_inactive_proxy_workers(
            &self.db.worker_db,
            gradient_types::now(),
        )
        .await?;
        self.remove_worker_missing_from_proxy(removed).await
    }

    pub(crate) async fn remove_worker_missing_from_proxy(
        &self,
        workers: Vec<String>,
    ) -> anyhow::Result<()> {
        let mut outcome = Ok(true);
        for worker in workers {
            outcome = outcome.and(self.remove_worker_if_not_proxy_added(&worker).await);
        }
        outcome.map(drop)
    }

    pub async fn remove_worker_if_not_proxy_added(&self, worker: &str) -> anyhow::Result<bool> {
        if self.is_proxy_added_worker(worker).await? {
            return Ok(false);
        }
        self.remove_worker(worker).await?;
        Ok(true)
    }

    async fn is_proxy_added_worker(&self, worker_id: &str) -> anyhow::Result<bool> {
        let added =
            proxy_added_workers::find_added_worker_by_id(&self.db.worker_db, worker_id).await?;
        Ok(added.is_some())
    }

    async fn requeue_jobs_for_removed_workers(&self) -> anyhow::Result<()> {
        let workers: Vec<String> = self
            .call(|reply| SchedulerMsg::GetWorkersToCheck { reply })
            .await?
            .into_iter()
            .collect();
        let removed =
            proxy_added_workers::find_removed_proxy_workers(&self.db.worker_db, &workers).await?;
        let mut outcome = Ok(());
        for worker in removed {
            outcome = outcome.and(
                self.requeue_local_worker_jobs_unless_proxy_added(&worker)
                    .await,
            );
        }
        outcome
    }

    async fn requeue_local_worker_jobs_unless_proxy_added(
        &self,
        worker: &str,
    ) -> anyhow::Result<()> {
        if self.is_proxy_added_worker(worker).await? {
            return Ok(());
        }
        self.cast(SchedulerMsg::Reauth {
            worker: worker.to_owned(),
        })
        .await?;
        self.remove_local_worker_and_requeue(worker).await
    }

    pub(crate) async fn sync_worker_drain_state(&self) -> anyhow::Result<()> {
        let _refresh = self.drained_workers.refresh_lock.lock().await;
        let wanted = load_drained_worker_ids(&self.db.worker_db).await?;
        self.drained_workers.replace_all(wanted.clone());
        let connected = self
            .call(|reply| SchedulerMsg::GetConnectedWorkers { reply })
            .await?;
        let mut no_longer_drained = Vec::new();
        for worker in connected {
            let drained = contains_worker_or_proxy(
                &wanted,
                &worker.worker_id,
                worker.proxy_worker_id.as_deref(),
            );
            match (worker.admin_stop_requested, drained) {
                (false, true) => {
                    self.mark_connected_worker_draining_by_admin(&worker.worker_id)
                        .await;
                }
                (true, false) => no_longer_drained.push(worker.worker_id),
                _ => {}
            }
        }
        let removed =
            proxy_added_workers::find_removed_proxy_workers(&self.db.worker_db, &no_longer_drained)
                .await?;
        for worker in no_longer_drained {
            if !removed.contains(&worker) {
                self.clear_worker_draining(&worker).await;
            }
        }
        Ok(())
    }

    pub(crate) async fn notify_worker_control_change(&self) {
        if let Err(e) = notify_channel(&self.db.worker_db, NotifyChannel::WorkerControlChange).await
        {
            warn!(error = %e, "Failed to notify the other server instances about a worker command. They apply it on their next periodic check.");
        }
    }
}
