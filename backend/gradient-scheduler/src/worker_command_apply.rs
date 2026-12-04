/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::Arc;
use std::time::Duration;

use gradient_db::cross_instance_worker_commands::{
    clear_abort_requests_for_local_dispatches, clear_recheck_access_return_worker_ids,
    load_drained_worker_ids,
};
use gradient_db::notifications::{NotifyChannel, notify_channel};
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
        let server_instance = self.db.server_instance_id;
        let aborts =
            clear_abort_requests_for_local_dispatches(&self.db.worker_db, server_instance).await?;
        if !aborts.is_empty() {
            let running = self
                .call(|reply| SchedulerMsg::CancelJobs {
                    job_ids: aborts,
                    reply,
                })
                .await?;
            for (worker_id, job_id) in running {
                info!(%worker_id, %job_id, "sent AbortJob to worker");
            }
        }
        for worker in
            clear_recheck_access_return_worker_ids(&self.db.worker_db, server_instance).await?
        {
            self.cast(SchedulerMsg::Reauth { worker }).await?;
        }
        self.sync_worker_drain_state().await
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
