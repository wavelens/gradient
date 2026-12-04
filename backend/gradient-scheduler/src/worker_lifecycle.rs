/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::events::worker;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use sea_orm::ActiveValue::Set;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder,
    QuerySelect,
};
use tracing::{debug, info, warn};

use gradient_types::ids::ProjectId;
use gradient_wire::types::{BuildStage, GradientCapabilities};
use gradient_wire::worker_store_path_bloom_filter::WorkerStorePathBloomFilter;

use crate::Scheduler;
use crate::actor::{Registered, Registration, SchedulerMsg, WorkerCapabilities, WorkerMetrics};
use crate::build;
use crate::jobs::{AwaitingReclaim, PendingJob, reclaim_grace};
use crate::waiting_state::WaitingRefresh;
use crate::worker_memory::{WorkerProjectAccessAndCapabilities, WorkerReports};
use gradient_db::scheduling::assignment_record::{
    abandon_open_assignments, keys_with_open_assignment,
};
use gradient_entity::ids::DispatchedJobId;
use gradient_pool::ProjectAccess;
use gradient_pool::session_port::{SessionPort, SessionSignal};

#[derive(Debug, Clone, Copy)]
pub struct ConnectionFacts {
    pub reclaims_jobs: bool,
    pub protocol_version: u16,
}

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
    ) -> Result<Registered> {
        let caps_json = serde_json::to_value(&capabilities).unwrap_or(serde_json::Value::Null);
        let projects = match &project_access {
            ProjectAccess::AllProjects => Vec::new(),
            ProjectAccess::OnlyListedProjects(projects) => projects.iter().copied().collect(),
        };
        let port = Arc::clone(&session);
        let registration = Registration {
            worker: worker_id.to_owned(),
            capabilities,
            project_access,
            session,
            active: Vec::new(),
            reclaims_jobs: connection.reclaims_jobs,
            protocol_version: connection.protocol_version,
            held_jobs_wait_deadline: self.held_jobs_wait_deadline(),
            is_new_worker_connection: true,
        };
        let mut registered = self
            .send_worker_registration_and_apply_last_reported_state(
                registration,
                WorkerReports::default(),
            )
            .await?;
        self.workers.forget(worker_id);
        self.pre_warm.forget(worker_id);
        if self.drained_workers.contains(worker_id) {
            self.mark_worker_draining(worker_id).await;
            port.signal(SessionSignal::Draining);
        }
        if !connection.reclaims_jobs {
            self.close_unclaimed_assignments(worker_id).await;
        }
        self.requeue_held(std::mem::take(&mut registered.unreclaimed))
            .await;
        self.record_worker_connection(worker_id, caps_json).await;
        self.db.events.publish(worker::Connected {
            worker_id: worker_id.to_owned(),
            projects,
        });
        Ok(registered)
    }

    /// The cutoff is keeping this from stealing another closer's row. A row this process handed out
    /// is closed by the worker's terminal report on a detached task. A blanket close by worker id
    /// would rewrite a `Completed` dispatch as `Abandoned` across a deploy.
    async fn close_unclaimed_assignments(&self, worker_id: &str) {
        match gradient_db::scheduling::assignment_record::abandon_open_assignments_for_worker(
            &self.db.worker_db,
            worker_id,
            self.started_at.naive_utc(),
        )
        .await
        {
            Ok(rows) if rows > 0 => {
                info!(%worker_id, rows, "closed dispatch rows a registering worker no longer runs");
            }
            Ok(_) => {}
            Err(e) => {
                warn!(error = %e, %worker_id, "failed to close the worker's open dispatch rows")
            }
        }
    }

    pub async fn reattach_worker(
        &self,
        worker_id: &str,
        capabilities: GradientCapabilities,
        project_access: ProjectAccess,
        session: Arc<dyn SessionPort>,
        active: Vec<crate::jobs::Reattached>,
        connection: ConnectionFacts,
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
            held_jobs_wait_deadline: self.held_jobs_wait_deadline(),
            is_new_worker_connection: false,
        };
        self.send_worker_registration_and_apply_last_reported_state(registration, reports)
            .await
    }

    fn held_jobs_wait_deadline(&self) -> Instant {
        Instant::now() + Duration::from_secs(self.db.config.proto.assignment_reclaim_grace_secs)
    }

    async fn send_worker_registration_and_apply_last_reported_state(
        &self,
        registration: Registration,
        reports: WorkerReports,
    ) -> Result<Registered> {
        let worker_id = registration.worker.clone();
        let mut registered = self
            .call(|reply| SchedulerMsg::Register(registration, reply))
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!("Worker {worker_id} already connected to this scheduler")
            })?;
        let worker_id = worker_id.as_str();
        let revoked: Vec<PendingJob> = std::mem::take(&mut registered.revoked)
            .into_iter()
            .map(|(_, job)| job)
            .collect();
        self.requeue_revoked_jobs(worker_id, &revoked).await;
        if let Some(caps) = reports.capabilities {
            self.update_worker_capabilities(worker_id, caps).await;
        }
        if let Some(metrics) = reports.metrics {
            self.update_worker_metrics(worker_id, metrics).await;
        }

        Ok(registered)
    }

    async fn record_worker_connection(&self, worker_id: &str, capabilities: serde_json::Value) {
        let conn = gradient_entity::worker_connection::Model {
            id: gradient_entity::ids::WorkerConnectionId::now_v7(),
            worker_id: worker_id.to_string(),
            connected_at: gradient_types::now(),
            capabilities,
            ..Default::default()
        }
        .into_active_model();

        if let Err(e) = gradient_entity::worker_connection::Entity::insert(conn)
            .exec(&self.db.worker_db)
            .await
        {
            warn!(error = %e, %worker_id, "failed to insert worker_connection");
        }
    }

    async fn close_worker_connection(&self, worker_id: &str) {
        let conn = gradient_entity::worker_connection::Entity::find()
            .filter(gradient_entity::worker_connection::Column::WorkerId.eq(worker_id))
            .filter(gradient_entity::worker_connection::Column::DisconnectedAt.is_null())
            .order_by_desc(gradient_entity::worker_connection::Column::ConnectedAt)
            .one(&self.db.worker_db)
            .await;
        if let Ok(Some(conn)) = conn {
            let mut am = conn.into_active_model();
            am.disconnected_at = Set(Some(gradient_types::now()));
            if let Err(e) = am.update(&self.db.worker_db).await {
                warn!(error = %e, %worker_id, "failed to close worker_connection");
            }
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
        let revoked_jobs = self
            .call(|reply| SchedulerMsg::ReplaceWorkerAuthorization {
                worker,
                project_access,
                capabilities,
                reply,
            })
            .await
            .unwrap_or_default();
        debug!(%worker_id, "replaced worker authorization");
        self.requeue_revoked_jobs(worker_id, &revoked_jobs).await;
    }

    pub(crate) async fn requeue_revoked_jobs(&self, worker_id: &str, revoked_jobs: &[PendingJob]) {
        if revoked_jobs.is_empty() {
            return;
        }
        info!(%worker_id, aborted = revoked_jobs.len(), "aborted jobs that the worker can no longer run");
        build::requeue_orphaned_jobs(
            &self.db,
            &self.graph,
            revoked_jobs,
            &Default::default(),
            gradient_graph::OrphanCause::AccessRevoked,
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

    pub async fn enter_build_stage(&self, worker_id: &str, job_id: &str, stage: BuildStage) {
        let _ = self
            .cast(SchedulerMsg::EnterStage {
                worker: worker_id.to_owned(),
                job_id: job_id.to_owned(),
                stage,
            })
            .await;
    }

    pub async fn unregister_worker(&self, worker_id: &str) {
        let grace = self.reclaim_grace_of(worker_id);
        self.workers.forget(worker_id);
        self.pre_warm.forget(worker_id);
        self.close_worker_connection(worker_id).await;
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
            Ok(gone) => {
                self.requeue_disconnected_worker_orphaned_jobs_and_settle_lost_cluster_members(
                    worker_id, gone,
                )
                .await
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
        build::requeue_orphaned_jobs(
            &self.db,
            &self.graph,
            &gone.requeued,
            &gone.observed_peak_ram_mb,
            gradient_graph::OrphanCause::WorkerLost,
        )
        .await;
        for lost in gone.cluster_members {
            let report = crate::cluster::MemberReport::Lost { job: lost.job };
            if let Err(e) = self.on_cluster_member_closed(&lost.key, report).await {
                warn!(error = %e, %worker_id, key = %lost.key, "settling a lost cluster member failed");
            }
        }
    }

    fn reclaim_grace_of(&self, worker_id: &str) -> Duration {
        let configured = Duration::from_secs(self.db.config.proto.assignment_reclaim_grace_secs);
        let exits_at = self
            .workers
            .reports(worker_id)
            .metrics
            .and_then(|m| m.exits_at);
        reclaim_grace(configured, exits_at, Instant::now())
    }

    pub async fn requeue_unreclaimed(&self, now: Instant) {
        let unreclaimed = self
            .call(|reply| SchedulerMsg::TakeUnreclaimed { now, reply })
            .await
            .unwrap_or_default();
        if unreclaimed.is_empty() {
            return;
        }
        let connected = self
            .worker_ids_connected_to_other_instances(
                unreclaimed.iter().map(|(_, held)| held.worker.clone()),
            )
            .await;
        let (elsewhere, unreclaimed): (Vec<_>, Vec<_>) =
            unreclaimed.into_iter().partition(|(_, held)| {
                held.cluster_attempt_id.is_none() && connected.contains(&held.worker)
            });
        if !elsewhere.is_empty() {
            info!(
                jobs = elsewhere.len(),
                "left held jobs to the session their worker reconnected on"
            );
        }
        self.requeue_held(unreclaimed).await;
    }

    async fn worker_ids_connected_to_other_instances(
        &self,
        workers: impl Iterator<Item = String>,
    ) -> HashSet<String> {
        let mut remote = Vec::new();
        for worker in workers.collect::<HashSet<_>>() {
            if !self.is_worker_connected(&worker).await {
                remote.push(worker);
            }
        }
        gradient_entity::worker_connection::Entity::find()
            .select_only()
            .column(gradient_entity::worker_connection::Column::WorkerId)
            .filter(gradient_entity::worker_connection::Column::WorkerId.is_in(remote))
            .filter(gradient_entity::worker_connection::Column::DisconnectedAt.is_null())
            .into_tuple::<String>()
            .all(&self.db.worker_db)
            .await
            .unwrap_or_else(|e| {
                warn!(error = %e, "reading the connected workers failed");
                Vec::new()
            })
            .into_iter()
            .collect()
    }

    pub(crate) async fn requeue_held(&self, held: Vec<(String, AwaitingReclaim)>) {
        let (members, held): (Vec<_>, Vec<_>) = held
            .into_iter()
            .partition(|(_, held)| held.cluster_attempt_id.is_some());
        let members = members
            .into_iter()
            .filter_map(|(key, held)| Some((key, held.job?)))
            .collect();
        self.report_lost_members(members).await;
        if held.is_empty() {
            return;
        }
        let observed_peak_ram_mb: HashMap<String, u64> = held
            .iter()
            .filter_map(|(key, held)| Some((key.clone(), held.observed_peak_ram_mb?)))
            .collect();
        let rows: Vec<DispatchedJobId> = held.iter().map(|(_, h)| h.assignment_id).collect();
        if let Err(e) = abandon_open_assignments(&self.db.worker_db, &rows).await {
            warn!(error = %e, "Failed to close held job rows. They stay held until the next sweep.");
            return self.put_back_in_reclaim_hold(held).await;
        }
        let keys: Vec<String> = held.iter().map(|(key, _)| key.clone()).collect();
        let reopened = match keys_with_open_assignment(&self.db.worker_db, &keys).await {
            Ok(reopened) => reopened,
            Err(e) => {
                warn!(error = %e, "Failed to read held jobs that another instance dispatched again. They remain held until the next sweep.");
                return self.put_back_in_reclaim_hold(held).await;
            }
        };
        let unreclaimed: Vec<_> = held
            .into_iter()
            .filter(|(key, _)| !reopened.contains(key))
            .collect();
        let keys: Vec<String> = unreclaimed.iter().map(|(key, _)| key.clone()).collect();
        let _ = self
            .call(|reply| SchedulerMsg::ReturnUnreclaimed { unreclaimed, reply })
            .await;
        info!(
            jobs = keys.len(),
            dispatched_again = reopened.len(),
            "re-queuing jobs no worker reclaimed"
        );
        build::requeue_closed_keys(
            &self.db,
            &self.graph,
            &keys,
            &observed_peak_ram_mb,
            gradient_graph::OrphanCause::WorkerLost,
        )
        .await;
        self.build_kick.kick();
    }

    pub(crate) async fn report_lost_members(&self, members: Vec<(String, PendingJob)>) {
        for (key, job) in members {
            let report = crate::cluster::MemberReport::Lost { job };
            if let Err(e) = self.on_cluster_member_closed(&key, report).await {
                warn!(error = %e, %key, "settling a lost cluster member failed");
            }
        }
    }

    async fn put_back_in_reclaim_hold(&self, held: Vec<(String, AwaitingReclaim)>) {
        let _ = self
            .call(|reply| SchedulerMsg::PutBackInReclaimHold { held, reply })
            .await;
    }

    pub async fn refresh_waiting_state(&self) -> Result<()> {
        let workers = self.board_workers().await?;
        let draining = self.draining.is_draining().await;
        let unbuildables = WaitingRefresh {
            db: &self.waiting_refresh_database_pool,
            graph: &self.graph,
            memo: &self.scoring.assessments,
            progress: &self.waiting_refresh_state_between_passes,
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
            .call(|reply| SchedulerMsg::MarkDraining { worker, reply })
            .await;
        info!(%worker_id, "worker marked draining");
    }

    pub async fn mark_worker_draining_by_admin(&self, worker_id: &str) -> bool {
        self.drained_workers.insert(worker_id);
        let Some(port) = self.worker_port(worker_id).await else {
            return false;
        };
        self.mark_worker_draining(worker_id).await;
        port.signal(SessionSignal::Draining);
        true
    }

    pub async fn cancel_worker_admin_drain(&self, worker_id: &str) -> bool {
        self.drained_workers.remove(worker_id);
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
