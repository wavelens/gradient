/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::events::worker;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use sea_orm::{EntityTrait, IntoActiveModel};
use tracing::{debug, info, warn};

use gradient_types::ids::ProjectId;
use gradient_wire::Rejection;
use gradient_wire::types::{BuildStage, GradientCapabilities, JobKind};
use gradient_wire::worker_store_path_bloom_filter::WorkerStorePathBloomFilter;

use crate::Scheduler;
use crate::actor::{Registered, Registration, SchedulerMsg, WorkerCapabilities, WorkerMetrics};
use crate::build;
use crate::jobs::{AssignmentMessage, AwaitingReclaim, LostMember, RevokedJobs, reclaim_grace};
use crate::waiting_state::WaitingRefresh;
use crate::worker_memory::{WorkerProjectAccessAndCapabilities, WorkerReports};
use gradient_db::cross_instance_worker_commands::{
    delete_drained_worker, insert_drained_worker_if_absent, request_access_recheck,
};
use gradient_db::proxy_added_workers::find_added_worker_by_id;
use gradient_db::scheduling::assignment_record::{
    abandon_jobs_on_closed_connections, abandon_unreported_jobs,
    abandon_worker_jobs_except_reported, assignment_rows,
};
use gradient_db::worker_connection::{
    close_connection_and_hold_jobs, has_open_connection, is_connection_closed,
    replace_worker_connection, set_jobs_held_until,
};
use gradient_entity::ids::{DispatchedJobId, WorkerConnectionId};
use gradient_entity::worker_connection::ConnectionCloseReason;
use gradient_graph::OrphanCause;
use gradient_pool::ProjectAccess;
use gradient_pool::session_port::{SessionPort, SessionSignal};

#[derive(Debug, Clone, Default)]
pub struct ConnectionFacts {
    pub reclaims_jobs: bool,
    pub protocol_version: u16,
    pub worker_reconnect_timeout: Option<Duration>,
    pub proxy_worker_id: Option<String>,
    pub manages_workers: bool,
}

const WORKER_CONNECTION_CLOSE_RETRY_FIRST_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_CLOSE_CONNECTION_DELAY: Duration = Duration::from_secs(30);
const DEFAULT_RECLAIM_GRACE: Duration = Duration::from_secs(30);

pub(crate) async fn record_worker_sample(
    db: &impl sea_orm::ConnectionTrait,
    info: &gradient_pool::WorkerInfo,
) {
    let sample = gradient_entity::worker_sample::Model {
        id: gradient_entity::ids::WorkerSampleId::now_v7(),
        worker_id: info.id.clone(),
        at: gradient_types::now(),
        cpu_usage_pct: info.cpu_usage_pct,
        ram_free_mb: info.ram_free_mb.map(|v| v as i64),
        ram_total_mb: Some(info.ram_total_mb as i64),
        disk_speed_mbps: info.disk_speed_mbps,
        upload_speed_mbps: info.upload_speed_mbps,
        download_speed_mbps: info.download_speed_mbps,
        assigned_jobs: i32::try_from(info.assigned_job_count).unwrap_or(i32::MAX),
        max_concurrent_builds: info.max_concurrent_builds as i32,
        state: info.draining.into(),
        capabilities: serde_json::to_value(&info.capabilities).unwrap_or(serde_json::Value::Null),
        architectures: info.architectures.clone(),
    }
    .into_active_model();

    if let Err(e) = gradient_entity::worker_sample::Entity::insert(sample)
        .exec(db)
        .await
    {
        warn!(error = %e, worker_id = %info.id, "failed to insert worker_sample");
    }
}

impl Scheduler {
    pub async fn is_worker_connected(&self, worker_id: &str) -> bool {
        let worker = worker_id.to_owned();
        self.call(|reply| SchedulerMsg::IsConnected { worker, reply })
            .await
            .unwrap_or(false)
    }

    pub async fn is_worker_connected_anywhere(&self, worker_id: &str) -> Result<bool> {
        if self.is_worker_connected(worker_id).await {
            return Ok(true);
        }
        Ok(has_open_connection(&self.db.worker_db, worker_id).await?)
    }

    pub async fn worker_port(&self, worker: &str) -> Option<Arc<dyn SessionPort>> {
        let worker = worker.to_owned();
        self.call(|reply| SchedulerMsg::WorkerPort { worker, reply })
            .await
            .ok()
            .flatten()
    }

    pub async fn stale_workers(&self, now_ms: i64, timeout_ms: i64) -> Vec<String> {
        self.call(|reply| SchedulerMsg::StaleWorkers {
            now_ms,
            timeout_ms,
            reply,
        })
        .await
        .unwrap_or_default()
    }

    pub async fn worker_authorized_for_project(&self, worker_id: &str, project: ProjectId) -> bool {
        let worker = worker_id.to_owned();
        self.call(|reply| SchedulerMsg::AuthorizedFor {
            worker,
            project,
            reply,
        })
        .await
        .unwrap_or(false)
    }

    pub async fn register_worker(
        &self,
        worker_id: &str,
        capabilities: GradientCapabilities,
        project_access: ProjectAccess,
        session: Arc<dyn SessionPort>,
        connection: ConnectionFacts,
        assignment_sender: tokio::sync::mpsc::UnboundedSender<AssignmentMessage>,
    ) -> Result<Registered> {
        let reclaims_jobs = connection.reclaims_jobs;
        let caps_json = serde_json::to_value(&capabilities).unwrap_or(serde_json::Value::Null);
        let projects = match &project_access {
            ProjectAccess::AllProjects => Vec::new(),
            ProjectAccess::OnlyListedProjects(projects) => projects.iter().copied().collect(),
        };
        let registration = Registration {
            worker: worker_id.to_owned(),
            capabilities,
            project_access,
            session,
            active: Vec::new(),
            reclaims_jobs,
            protocol_version: connection.protocol_version,
            held_jobs_wait_deadline: self
                .held_jobs_wait_deadline(connection.worker_reconnect_timeout),
            is_new_worker_connection: true,
            proxy_worker_id: connection.proxy_worker_id.clone(),
            manages_workers: connection.manages_workers,
            assignment_sender,
        };
        let mut registered = self
            .send_worker_registration_and_apply_last_reported_state(
                registration,
                WorkerReports::default(),
            )
            .await?;
        let connection_id = match self
            .insert_worker_connection(worker_id, caps_json, &connection)
            .await
        {
            Ok(connection_id) => connection_id,
            Err(e) => {
                self.unregister_worker(worker_id).await;
                return Err(e);
            }
        };
        self.workers.forget(worker_id);
        self.workers.update(worker_id, |r| {
            r.reconnect_timeout = connection.worker_reconnect_timeout;
        });
        self.pre_warm.forget(worker_id);
        if self
            .drained_workers
            .contains_worker_or_proxy(worker_id, connection.proxy_worker_id.as_deref())
        {
            self.mark_connected_worker_draining_by_admin(worker_id)
                .await;
        }
        self.requeue_held(std::mem::take(&mut registered.unreclaimed))
            .await;
        if !reclaims_jobs {
            self.requeue_unreported_dispatches(worker_id, &[], connection_id)
                .await;
        }
        self.db.events.publish(worker::Connected {
            worker_id: worker_id.to_owned(),
            projects,
        });
        Ok(registered)
    }

    pub(crate) async fn requeue_unreported_dispatches(
        &self,
        worker_id: &str,
        reported: &[DispatchedJobId],
        connection: WorkerConnectionId,
    ) {
        let mut dispatches_to_keep = reported.to_vec();
        match self
            .call(|reply| SchedulerMsg::ActiveDispatchIdsForEndedWorker {
                worker: worker_id.to_owned(),
                reply,
            })
            .await
        {
            Ok(ended_worker_dispatch_ids) => dispatches_to_keep.extend(ended_worker_dispatch_ids),
            Err(e) => {
                warn!(error = %e, %worker_id, "Failed to look up active dispatches with a reported end for the reconnected worker. Leaving unreported dispatches open so a later sweep can close abandoned ones.");
                return;
            }
        }
        let keys = match abandon_unreported_jobs(
            &self.db.worker_db,
            worker_id,
            &dispatches_to_keep,
            connection,
        )
        .await
        {
            Ok(keys) if keys.is_empty() => return,
            Ok(keys) => keys,
            Err(e) => {
                warn!(error = %e, %worker_id, "Failed to close the dispatch rows of jobs that the worker no longer runs. A sweep of workers that did not reconnect can close them later.");
                return;
            }
        };
        info!(%worker_id, rows = keys.len(), "closed the dispatch rows of jobs that the worker no longer runs");
        build::requeue_closed_keys(
            &self.db,
            &self.graph,
            &keys,
            &Default::default(),
            OrphanCause::WorkerLost,
        )
        .await;
        self.build_kick.kick();
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "arg-heavy; refactor tracked in #503"
    )]
    pub async fn reattach_worker(
        &self,
        worker_id: &str,
        capabilities: GradientCapabilities,
        project_access: ProjectAccess,
        session: Arc<dyn SessionPort>,
        active: Vec<crate::jobs::Reattached>,
        connection: ConnectionFacts,
        assignment_sender: tokio::sync::mpsc::UnboundedSender<AssignmentMessage>,
    ) -> Result<Registered> {
        let reports = self.workers.reports(worker_id);
        let authorization =
            reports
                .authorization
                .clone()
                .unwrap_or(WorkerProjectAccessAndCapabilities {
                    project_access,
                    capabilities,
                });
        let registration = Registration {
            worker: worker_id.to_owned(),
            capabilities: authorization.capabilities,
            project_access: authorization.project_access,
            session,
            active,
            reclaims_jobs: connection.reclaims_jobs,
            protocol_version: connection.protocol_version,
            held_jobs_wait_deadline: self
                .held_jobs_wait_deadline(connection.worker_reconnect_timeout),
            is_new_worker_connection: false,
            proxy_worker_id: connection.proxy_worker_id,
            manages_workers: connection.manages_workers,
            assignment_sender,
        };
        self.send_worker_registration_and_apply_last_reported_state(registration, reports)
            .await
    }

    pub async fn finished_or_missing_dispatch_ids(
        &self,
        ids: &[DispatchedJobId],
    ) -> Result<HashSet<DispatchedJobId>> {
        let open: HashSet<DispatchedJobId> =
            gradient_db::scheduling::assignment_record::assignment_rows(&self.db.worker_db, ids)
                .await?
                .into_iter()
                .filter(|row| row.finished_at.is_none())
                .map(|row| row.id)
                .collect();
        Ok(ids
            .iter()
            .copied()
            .filter(|id| !open.contains(id))
            .collect())
    }

    pub(crate) fn held_jobs_wait_deadline(&self, reconnect_timeout: Option<Duration>) -> Instant {
        Instant::now() + self.reconnect_grace(reconnect_timeout)
    }

    fn reconnect_grace(&self, reconnect_timeout: Option<Duration>) -> Duration {
        reconnect_timeout.unwrap_or(Duration::from_secs(
            self.db.config.proto.assignment_reclaim_grace_secs,
        ))
    }

    pub(crate) fn disconnect_job_hold_duration(
        &self,
        reconnect_timeout: Option<Duration>,
    ) -> Duration {
        unapplied_reports_hold_duration(self.reconnect_grace(reconnect_timeout))
    }

    async fn send_worker_registration_and_apply_last_reported_state(
        &self,
        registration: Registration,
        reports: WorkerReports,
    ) -> Result<Registered> {
        let worker_id = registration.worker.clone();
        let manages_workers = registration.manages_workers;
        let mut registered = self
            .call(|reply| SchedulerMsg::Register(registration, reply))
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!("Worker {worker_id} already connected to this scheduler")
            })?;
        let worker_id = worker_id.as_str();
        let revoked = std::mem::take(&mut registered.revoked);
        self.requeue_revoked_jobs(worker_id, &revoked).await;
        if let Some(caps) = reports.capabilities {
            self.update_worker_capabilities(worker_id, caps).await;
        }
        if let Some(metrics) = reports.metrics {
            self.update_worker_metrics(worker_id, metrics).await;
        }
        for (kind, limit) in reports.parallel_job_limits {
            self.update_job_limit(worker_id, kind, limit).await;
        }
        if !reports.vm_kinds.is_empty() {
            self.set_vm_kinds(worker_id, reports.vm_kinds).await?;
        }
        if manages_workers && let Err(e) = self.sync_other_instance_workers().await {
            warn!(error = %e, %worker_id, "Failed to load workers from other server instances. The proxy doesn't receive the report on queued and running work until the next attempt, at most 5 seconds later.");
        }

        Ok(registered)
    }

    async fn insert_worker_connection(
        &self,
        worker_id: &str,
        capabilities: serde_json::Value,
        facts: &ConnectionFacts,
    ) -> Result<WorkerConnectionId> {
        let display_name = match &facts.proxy_worker_id {
            Some(proxy) => {
                let added = find_added_worker_by_id(&self.db.worker_db, worker_id)
                    .await?
                    .filter(|added| added.proxy_worker_id == *proxy)
                    .ok_or(Rejection::WorkerDeactivated)?;
                Some(added.display_name)
            }
            None => None,
        };
        let row = gradient_entity::worker_connection::Model {
            id: WorkerConnectionId::now_v7(),
            worker_id: worker_id.to_owned(),
            connected_at: gradient_types::now(),
            capabilities,
            server_instance: Some(self.db.server_instance_id),
            proxy_worker_id: facts.proxy_worker_id.clone(),
            display_name,
            ..Default::default()
        };
        let grace = self.reconnect_grace(facts.worker_reconnect_timeout);
        let connection = replace_worker_connection(&self.db.worker_db, row, jobs_held_until(grace))
            .await
            .context("Record the connection of the worker on this server instance.")?;
        self.worker_connection_ids
            .lock()
            .insert(worker_id.to_owned(), connection);
        Ok(connection)
    }

    pub fn set_unapplied_report_count_receiver(
        &self,
        worker_id: &str,
        unapplied_reports: tokio::sync::watch::Receiver<usize>,
    ) {
        let mut watches = self.worker_unapplied_report_watches.lock();
        watches.retain(|_, watch| watch.has_changed().is_ok());
        watches.insert(worker_id.to_owned(), unapplied_reports);
    }

    fn take_unapplied_report_count_receiver_if_zero(
        &self,
        worker_id: &str,
    ) -> Option<tokio::sync::watch::Receiver<usize>> {
        let mut watches = self.worker_unapplied_report_watches.lock();
        let watch = watches.get(worker_id)?.clone();
        if *watch.borrow() == 0 {
            watches.remove(worker_id);
        }
        Some(watch)
    }

    async fn hold_worker_jobs_on_disconnect(
        &self,
        worker_id: &str,
        connection: Option<WorkerConnectionId>,
        grace: Duration,
        reason: ConnectionCloseReason,
    ) {
        let Some(connection) = connection else {
            return;
        };
        let held_until = jobs_held_until(grace);
        if let Err(e) =
            close_connection_and_hold_jobs(&self.db.worker_db, connection, held_until, reason).await
        {
            warn!(error = %e, %worker_id, "Failed to close the worker connection. Retrying in the background.");
            self.db.shutdown.spawn(retry_close_connection(
                self.db.clone(),
                worker_id.to_owned(),
                connection,
                held_until,
                reason,
            ));
        }
    }

    pub async fn replace_worker_authorization(
        &self,
        worker_id: &str,
        project_access: ProjectAccess,
        capabilities: GradientCapabilities,
    ) {
        self.workers.update(worker_id, |r| {
            r.authorization = Some(WorkerProjectAccessAndCapabilities {
                project_access: project_access.clone(),
                capabilities: capabilities.clone(),
            })
        });
        let worker = worker_id.to_owned();
        let revoked = self
            .call(|reply| SchedulerMsg::ReplaceWorkerAuthorization {
                worker,
                project_access,
                capabilities,
                reply,
            })
            .await
            .unwrap_or_default();
        debug!(%worker_id, "replaced worker authorization");
        self.requeue_revoked_jobs(worker_id, &revoked).await;
    }

    pub(crate) async fn requeue_revoked_jobs(&self, worker_id: &str, revoked: &RevokedJobs) {
        if revoked.is_empty() {
            return;
        }
        let requeued: Vec<DispatchedJobId> = revoked
            .requeued_jobs
            .iter()
            .map(|(_, assignment_id)| *assignment_id)
            .collect();
        info!(%worker_id, aborted = requeued.len() + revoked.cluster_members.len(), "aborted jobs that the worker can no longer run");
        self.report_lost_members(revoked.cluster_members.clone())
            .await;
        build::close_dispatch_rows_and_requeue_jobs(
            &self.db,
            &self.graph,
            &requeued,
            &Default::default(),
            OrphanCause::AccessRevoked,
        )
        .await;
        self.build_kick.kick();
    }

    pub async fn request_reauth(&self, worker_id: &str) {
        let _ = self
            .cast(SchedulerMsg::Reauth {
                worker: worker_id.to_owned(),
            })
            .await;
        match request_access_recheck(&self.db.worker_db, worker_id, self.db.server_instance_id)
            .await
        {
            Ok(0) => {}
            Ok(_) => self.notify_worker_control_change().await,
            Err(e) => {
                warn!(error = %e, %worker_id, "Failed to ask the other server instances to re-check the project access of the worker.");
            }
        }
    }

    pub async fn update_worker_capabilities(&self, worker_id: &str, caps: WorkerCapabilities) {
        self.workers
            .update(worker_id, |r| r.capabilities = Some(caps.clone()));
        let worker = worker_id.to_owned();
        let _ = self
            .call(|reply| SchedulerMsg::UpdateCapabilities {
                worker,
                caps,
                reply,
            })
            .await;
        debug!(%worker_id, "worker capabilities updated");
        self.build_kick.kick();
        self.refresh_pre_warm().await;
    }

    pub async fn update_job_limit(&self, worker_id: &str, kind: JobKind, limit: u32) {
        self.workers.update(worker_id, |r| {
            r.parallel_job_limits.insert(kind.clone(), limit);
        });
        let _ = self
            .cast(SchedulerMsg::UpdateJobLimit {
                worker: worker_id.to_owned(),
                kind,
                limit,
            })
            .await;
    }

    pub async fn record_legacy_request_job(&self, worker_id: &str, kind: JobKind) {
        let _ = self
            .cast(SchedulerMsg::RequestJobFromOldWorker {
                worker: worker_id.to_owned(),
                kind,
            })
            .await;
    }

    pub async fn update_worker_metrics(&self, worker_id: &str, metrics: WorkerMetrics) {
        self.workers
            .update(worker_id, |r| r.metrics = Some(metrics.clone()));
        let worker = worker_id.to_owned();
        let _ = self
            .call(|reply| SchedulerMsg::UpdateMetrics {
                worker,
                metrics,
                reply,
            })
            .await;
    }

    pub async fn set_worker_local_store_bloom_filter(
        &self,
        worker_id: &str,
        filter: WorkerStorePathBloomFilter,
    ) {
        let worker = worker_id.to_owned();
        let _ = self
            .call(|reply| SchedulerMsg::UpdateWorkerLocalStoreBloomFilter {
                worker,
                filter,
                reply,
            })
            .await;
    }

    pub async fn enter_build_stage(
        &self,
        worker_id: &str,
        job_id: &str,
        stage: BuildStage,
        held_drv_probe_words: Vec<[u64; 2]>,
    ) {
        let _ = self
            .cast(SchedulerMsg::EnterStage {
                worker: worker_id.to_owned(),
                job_id: job_id.to_owned(),
                stage,
                held_drv_probe_words,
            })
            .await;
    }

    pub async fn unregister_worker_if_current(
        &self,
        worker_id: &str,
        connection: Option<WorkerConnectionId>,
    ) {
        if self.current_worker_connection_id(worker_id) != connection {
            debug!(%worker_id, ?connection, "ended session is no longer the connection of the worker");
            return;
        }
        self.unregister_worker(worker_id).await;
    }

    pub(crate) async fn unregister_worker_if_connection_closed(&self, worker_id: &str) {
        let Some(connection) = self.current_worker_connection_id(worker_id) else {
            return;
        };
        match is_connection_closed(&self.db.worker_db, connection).await {
            Ok(true) => {
                if self.current_worker_connection_id(worker_id) == Some(connection)
                    && let Some(session) = self.worker_port(worker_id).await
                {
                    session.signal(SessionSignal::Close {
                        reason: "the worker connected to another server instance".to_owned(),
                    });
                }
                self.unregister_worker_if_current(worker_id, Some(connection))
                    .await;
            }
            Ok(false) => {}
            Err(e) => {
                warn!(%worker_id, error = %e, "Failed to read whether the worker connected to another server instance")
            }
        }
    }

    pub async fn unregister_worker(&self, worker_id: &str) {
        let close_reason = if self.db.shutdown.is_cancelled() {
            ConnectionCloseReason::ServerEnded
        } else {
            ConnectionCloseReason::Disconnected
        };
        self.unregister_and_reassign_input_fetches(
            worker_id,
            self.reclaim_grace_of(worker_id),
            close_reason,
        )
        .await;
        self.requeue_unreclaimed(Instant::now()).await;
    }

    pub(crate) async fn remove_worker(&self, worker_id: &str) -> Result<()> {
        self.request_reauth(worker_id).await;
        self.remove_local_worker_and_requeue(worker_id).await?;
        delete_drained_worker(&self.db.worker_db, worker_id).await?;
        self.apply_admin_drain_change().await;
        Ok(())
    }

    pub(crate) async fn remove_local_worker_and_requeue(&self, worker_id: &str) -> Result<()> {
        if self.is_worker_connected(worker_id).await {
            self.unregister_and_reassign_input_fetches(
                worker_id,
                Duration::ZERO,
                ConnectionCloseReason::ProxyRemovedWorker,
            )
            .await;
        }
        let worker = worker_id.to_owned();
        let held = self
            .call(|reply| SchedulerMsg::TakeUnlisted {
                worker: worker.clone(),
                listed: HashSet::new(),
                reply,
            })
            .await?;
        let held = self.split_held_jobs(held).await;
        match self.close_worker_jobs_except_reported(worker).await {
            Ok(closed) => {
                self.requeue_closed_held(held, closed).await;
                Ok(())
            }
            Err(e) => {
                self.put_back_in_reclaim_hold(held).await;
                Err(e)
            }
        }
    }

    async fn close_worker_jobs_except_reported(&self, worker: String) -> Result<HashSet<String>> {
        let reported = self
            .call(|reply| SchedulerMsg::ActiveDispatchIdsForEndedWorker {
                worker: worker.clone(),
                reply,
            })
            .await?;
        let closed = abandon_worker_jobs_except_reported(
            &self.db.worker_db,
            &worker,
            self.db.server_instance_id,
            &reported,
        )
        .await?;
        Ok(closed.into_iter().collect())
    }

    async fn unregister_and_reassign_input_fetches(
        &self,
        worker_id: &str,
        grace: Duration,
        close_reason: ConnectionCloseReason,
    ) {
        self.guest_channels.close_worker(worker_id);
        let reconnect_timeout = self.workers.reports(worker_id).reconnect_timeout;
        let connection = self.worker_connection_ids.lock().remove(worker_id);
        let unapplied_reports = self.take_unapplied_report_count_receiver_if_zero(worker_id);
        self.workers.forget(worker_id);
        self.pre_warm.forget(worker_id);
        let disconnect_job_hold_duration = self.disconnect_job_hold_duration(reconnect_timeout);
        let initial_job_hold_duration = if unapplied_reports
            .as_ref()
            .is_some_and(|watch| *watch.borrow() > 0)
        {
            grace.max(disconnect_job_hold_duration)
        } else {
            grace
        };
        self.hold_worker_jobs_on_disconnect(
            worker_id,
            connection,
            initial_job_hold_duration,
            close_reason,
        )
        .await;
        if let (Some(connection), Some(unapplied_reports)) = (connection, unapplied_reports) {
            self.db.shutdown.spawn(extend_jobs_held_until(
                self.db.clone(),
                connection,
                unapplied_reports,
                disconnect_job_hold_duration,
            ));
        }
        let worker = worker_id.to_owned();
        let held_attempts = self.cluster.book.unsettled_multi_node_attempts().await;
        match self
            .call(|reply| SchedulerMsg::Unregister {
                worker,
                grace,
                held_attempts,
                reply,
            })
            .await
        {
            Ok(mut gone) => {
                let held = std::mem::take(&mut gone.held_dispatch_ids);
                self.requeue_disconnected_worker_orphaned_jobs_and_settle_lost_cluster_members(
                    worker_id, gone,
                )
                .await;
                self.requeue_held_unsent(worker_id, &held).await;
            }
            Err(e) => {
                warn!(error = %e, %worker_id, "The scheduler core did not respond to the unregister call. Worker jobs don't return to the queue at this point. A recovery sweep can pick them up later.");
            }
        }
        self.reassign_input_fetches_of(worker_id).await;
        self.import_waits
            .release_import_waits_for_worker(worker_id)
            .await;
        self.db.events.publish(worker::Disconnected {
            worker_id: worker_id.to_owned(),
        });
        self.build_kick.kick();
    }

    async fn requeue_disconnected_worker_orphaned_jobs_and_settle_lost_cluster_members(
        &self,
        worker_id: &str,
        gone: crate::jobs::Disconnected,
    ) {
        match abandon_jobs_on_closed_connections(&self.db.worker_db, &gone.requeued).await {
            Ok(closed) => {
                build::requeue_closed_keys(
                    &self.db,
                    &self.graph,
                    &closed,
                    &gone.observed_peak_ram_mb,
                    OrphanCause::WorkerLost,
                )
                .await
            }
            Err(e) => {
                warn!(error = %e, %worker_id, "Could not close the job rows for the disconnected worker. A sweep for lost jobs can close them later and requeue them.");
            }
        }
        self.report_lost_members(gone.cluster_members).await;
    }

    fn reclaim_grace_of(&self, worker_id: &str) -> Duration {
        let reports = self.workers.reports(worker_id);
        reclaim_grace(
            self.reconnect_grace(reports.reconnect_timeout),
            reports.metrics.and_then(|m| m.exits_at),
            Instant::now(),
        )
    }

    async fn requeue_held_unsent(&self, worker_id: &str, held: &[DispatchedJobId]) {
        if held.is_empty() {
            return;
        }
        let sent: HashSet<DispatchedJobId> = match assignment_rows(&self.db.worker_db, held).await {
            Ok(rows) => rows.into_iter().map(|row| row.id).collect(),
            Err(e) => {
                warn!(error = %e, %worker_id, "The query for held jobs that reached the disconnected worker failed. Jobs that did not reach the worker return to the queue after the grace period for reclaim.");
                return;
            }
        };
        let worker = worker_id.to_owned();
        let assignments = held
            .iter()
            .filter(|id| !sent.contains(id))
            .copied()
            .collect();
        let _ = self
            .call(|reply| SchedulerMsg::ReturnUnsentAssignments {
                worker,
                assignments,
                reply,
            })
            .await;
    }

    pub async fn requeue_unreclaimed(&self, now: Instant) {
        let unreclaimed = self
            .call(|reply| SchedulerMsg::TakeUnreclaimed { now, reply })
            .await
            .unwrap_or_default();
        self.requeue_held(unreclaimed).await;
        self.retry_take_overs_abort_expired_nodes(now).await;
    }

    async fn split_held_jobs(
        &self,
        held: Vec<(String, AwaitingReclaim)>,
    ) -> Vec<(String, AwaitingReclaim)> {
        let (members, held): (Vec<_>, Vec<_>) = held
            .into_iter()
            .partition(|(_, held)| held.cluster_attempt_id.is_some());
        let members = members
            .into_iter()
            .filter_map(|(key, held)| {
                Some(LostMember {
                    attempt: held.cluster_attempt_id?,
                    assignment_id: held.assignment_id,
                    key,
                    job: held.job?,
                })
            })
            .collect();
        self.report_lost_members(members).await;
        held
    }

    pub(crate) async fn requeue_held(&self, held: Vec<(String, AwaitingReclaim)>) {
        let held = self.split_held_jobs(held).await;
        if held.is_empty() {
            return;
        }
        let rows: Vec<DispatchedJobId> = held.iter().map(|(_, h)| h.assignment_id).collect();
        let closed: HashSet<String> = match abandon_jobs_on_closed_connections(
            &self.db.worker_db,
            &rows,
        )
        .await
        {
            Ok(keys) => keys.into_iter().collect(),
            Err(e) => {
                warn!(error = %e, "Failed to close held job rows. They stay held until the next sweep.");
                return self.put_back_in_reclaim_hold(held).await;
            }
        };
        info!(
            jobs = closed.len(),
            owned_elsewhere = held.len() - closed.len(),
            "re-queuing jobs no worker reclaimed"
        );
        self.requeue_closed_held(held, closed).await;
    }

    async fn requeue_closed_held(
        &self,
        held: Vec<(String, AwaitingReclaim)>,
        closed: HashSet<String>,
    ) {
        let unreclaimed: Vec<_> = held
            .into_iter()
            .filter(|(key, _)| closed.contains(key))
            .collect();
        let observed_peak_ram_mb: HashMap<String, u64> = unreclaimed
            .iter()
            .filter_map(|(key, held)| Some((key.clone(), held.observed_peak_ram_mb?)))
            .collect();
        let _ = self
            .call(|reply| SchedulerMsg::ReturnUnreclaimed { unreclaimed, reply })
            .await;
        let keys: Vec<String> = closed.into_iter().collect();
        build::requeue_closed_keys(
            &self.db,
            &self.graph,
            &keys,
            &observed_peak_ram_mb,
            OrphanCause::WorkerLost,
        )
        .await;
        self.build_kick.kick();
    }

    pub(crate) async fn report_lost_members(&self, members: Vec<LostMember>) {
        for lost in members {
            let report = crate::cluster::MemberReport::Lost {
                job: lost.job,
                assignment_id: lost.assignment_id,
            };
            if let Err(e) = Box::pin(self.on_cluster_member_closed(&lost.key, report)).await {
                warn!(error = %e, key = %lost.key, "settling a lost cluster member failed");
            }
        }
    }

    async fn put_back_in_reclaim_hold(&self, held: Vec<(String, AwaitingReclaim)>) {
        let _ = self
            .call(|reply| SchedulerMsg::PutBackInReclaimHold { held, reply })
            .await;
    }

    pub async fn refresh_waiting_state(&self) -> Result<()> {
        #[cfg(test)]
        self.waiting_state_refresh_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let workers = self.all_job_workers().await?;
        let draining = self
            .draining
            .reload_from_postgres(&self.waiting_refresh_database_pool.worker_db)
            .await?;
        let pending_memory_need_by_build = self
            .call(|reply| SchedulerMsg::GetPendingBuildsByRequiredMemory { reply })
            .await?;
        let unbuildables = WaitingRefresh {
            db: &self.waiting_refresh_database_pool,
            graph: &self.graph,
            memo: &self.scoring.assessments,
            progress: &self.waiting_refresh_state_between_passes,
            pending_memory_need_by_build,
        }
        .run(&workers, draining)
        .await?;
        for unbuildable in unbuildables {
            self.abort_unbuildable_evaluation(unbuildable).await;
        }

        Ok(())
    }

    pub async fn board_workers(&self) -> Result<Vec<gradient_pool::WorkerInfo>> {
        self.call(|reply| SchedulerMsg::Workers { reply }).await
    }

    pub async fn mark_worker_draining(&self, worker_id: &str) {
        let worker = worker_id.to_owned();
        let _ = self
            .call(|reply| SchedulerMsg::MarkDraining {
                worker,
                admin_stop_requested: false,
                reply,
            })
            .await;
        info!(%worker_id, "worker marked draining");
    }

    pub(crate) async fn mark_connected_worker_draining_by_admin(&self, worker_id: &str) {
        let Some(port) = self.worker_port(worker_id).await else {
            return;
        };
        let worker = worker_id.to_owned();
        let _ = self
            .call(|reply| SchedulerMsg::MarkDraining {
                worker,
                admin_stop_requested: true,
                reply,
            })
            .await;
        port.signal(SessionSignal::Draining);
        info!(%worker_id, "worker marked draining");
    }

    pub async fn mark_worker_draining_by_admin(&self, worker_id: &str) -> Result<bool> {
        insert_drained_worker_if_absent(&self.db.worker_db, worker_id)
            .await
            .context("Failed to store the admin drain of the worker. Other server instances do not see it.")?;
        self.apply_admin_drain_change().await;
        self.is_worker_connected_anywhere(worker_id).await
    }

    pub async fn cancel_worker_admin_drain(&self, worker_id: &str) -> Result<bool> {
        delete_drained_worker(&self.db.worker_db, worker_id).await?;
        self.apply_admin_drain_change().await;
        self.is_worker_connected_anywhere(worker_id).await
    }

    async fn apply_admin_drain_change(&self) {
        self.notify_worker_control_change().await;
        if let Err(e) = self.sync_worker_drain_state().await {
            warn!(error = %e, "Failed to reload the admin drain for the worker. The previous state can stay in effect until the next check.");
        }
    }

    pub(crate) async fn clear_worker_draining(&self, worker_id: &str) -> bool {
        let worker = worker_id.to_owned();
        let connected = self
            .call(|reply| SchedulerMsg::CancelDraining { worker, reply })
            .await
            .unwrap_or(false);
        if connected {
            info!(%worker_id, "admin drain cancelled");
            self.build_kick.kick();
        }
        connected
    }
}

async fn retry_close_connection(
    db: gradient_db::DbContext,
    worker_id: String,
    connection: WorkerConnectionId,
    held_until: chrono::NaiveDateTime,
    reason: ConnectionCloseReason,
) {
    let mut delay = WORKER_CONNECTION_CLOSE_RETRY_FIRST_DELAY;
    loop {
        tokio::select! {
            () = db.shutdown.cancelled() => return,
            () = tokio::time::sleep(delay) => {}
        }
        match close_connection_and_hold_jobs(&db.worker_db, connection, held_until, reason).await {
            Ok(_) => {
                info!(%worker_id, "Closed the worker connection after a retry.");
                return;
            }
            Err(e) => {
                debug!(error = %e, %worker_id, "closing the worker connection failed again");
                delay = (delay * 2).min(MAX_RETRY_CLOSE_CONNECTION_DELAY);
            }
        }
    }
}

fn unapplied_reports_hold_duration(reclaim_grace: Duration) -> Duration {
    if reclaim_grace.is_zero() {
        DEFAULT_RECLAIM_GRACE
    } else {
        reclaim_grace
    }
}

async fn extend_jobs_held_until(
    db: gradient_db::DbContext,
    connection: WorkerConnectionId,
    mut unapplied_reports: tokio::sync::watch::Receiver<usize>,
    grace: Duration,
) {
    if *unapplied_reports.borrow() == 0 {
        return;
    }
    loop {
        if let Err(e) = set_jobs_held_until(&db.worker_db, connection, jobs_held_until(grace)).await
        {
            debug!(error = %e, %connection, "extending the job hold of the closed connection failed");
        }
        tokio::select! {
            () = db.shutdown.cancelled() => return,
            _ = unapplied_reports.wait_for(|count| *count == 0) => return,
            () = tokio::time::sleep(grace / 3) => {}
        }
    }
}

fn jobs_held_until(grace: Duration) -> chrono::NaiveDateTime {
    let now = gradient_types::now();
    chrono::TimeDelta::from_std(grace)
        .ok()
        .and_then(|grace| now.checked_add_signed(grace))
        .unwrap_or(chrono::NaiveDateTime::MAX)
}
