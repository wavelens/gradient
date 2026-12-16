/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Result;
use gradient_db::cross_instance_worker_commands::request_stop_after_phase_on_other_instances;
use gradient_db::exec_jobs::attempts;
use gradient_db::scheduling::assignment_record::exec_job_of_key;
use gradient_pool::session_port::SessionSignal;
use gradient_types::EExecJob;
use gradient_types::ids::ExecJobId;
use sea_orm::EntityTrait;
use tracing::warn;

use crate::Scheduler;
use crate::jobs::exec_job_key;

impl Scheduler {
    pub(crate) async fn stop_exec_jobs(&self, jobs: &[ExecJobId]) -> Result<()> {
        let mut signals = Vec::new();
        for &job in jobs {
            if let Some(open) = attempts::open_of_job(&self.db.worker_db, job).await? {
                signals.push((open.worker, stop_signal(job)));
            }
        }
        self.signal_workers(signals).await;
        let keys: Vec<String> = jobs.iter().map(|&job| exec_job_key(job)).collect();
        let requested = request_stop_after_phase_on_other_instances(
            &self.db.worker_db,
            &keys,
            self.db.server_instance_id,
        )
        .await?;
        if requested > 0 {
            self.notify_worker_control_change().await;
        }
        Ok(())
    }

    pub(crate) async fn resend_stop_at_phase_end(&self, worker_id: &str, job_id: &str) {
        let Some(exec_job) = exec_job_of_key(job_id) else {
            return;
        };
        match EExecJob::find_by_id(exec_job).one(&self.db.worker_db).await {
            Ok(Some(row)) if row.abort_requested_at.is_some() => {
                self.signal_workers(vec![(worker_id.to_owned(), stop_signal(exec_job))])
                    .await;
            }
            Ok(_) => {}
            Err(e) => warn!(error = %e, %job_id, "reading the abort request of an exec job failed"),
        }
    }
}

fn stop_signal(job: ExecJobId) -> SessionSignal {
    SessionSignal::StopJobAtPhaseEnd {
        job_id: exec_job_key(job),
    }
}
