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
use gradient_db::scheduling::assignment_record::exec_job_of_key;
use gradient_pool::session_port::SessionSignal;
use gradient_util::supervision::{Pass, PassError};
use tokio::sync::Notify;
use tracing::{info, warn};

use crate::Scheduler;
use crate::actor::SchedulerMsg;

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

    pub(crate) async fn sync_worker_drain_state(&self) -> anyhow::Result<()> {
        let _refresh = self.drained_workers.refresh_lock.lock().await;
        let wanted = load_drained_worker_ids(&self.db.worker_db).await?;
        let previous = self.drained_workers.replace_all(wanted.clone());
        for worker in wanted.difference(&previous) {
            if let Some(port) = self.worker_port(worker).await {
                self.mark_worker_draining(worker).await;
                port.signal(SessionSignal::Draining);
            }
        }
        for worker in previous.difference(&wanted) {
            self.clear_worker_draining(worker).await;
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
