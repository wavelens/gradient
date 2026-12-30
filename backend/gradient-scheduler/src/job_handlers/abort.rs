/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use gradient_db::audit_log::AuditLogWithEvents;
use gradient_db::evaluations::ids_of_tasks;
use gradient_db::lookup::by_id;
use gradient_db::products::{
    DeleteRefusal, ProductOwner, begin_delete_task_or_project, clear_failed_delete_fields,
    delete_task_or_project_with_published_sboms,
};
use gradient_db::projects::workers::worker_ids_for_project;
use gradient_db::scheduling::assignment_record::{abandon_open_assignments, shared_build_of_key};
use gradient_db::status::{
    BuildRefusal, EvaluationAbortReasonWithUserIdAndReplacementId, EvaluationAborter,
    EvaluationWarning, abort_waiting_evaluation_if_unchanged, mark_evaluation_aborted,
};
use gradient_entity::evaluation::AbortReason;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_graph::{GcRequest, OrphanCause, Transition, load_evaluation_reference_ids};
use gradient_types::*;
use sea_orm::TransactionTrait;
use sea_orm::prelude::Uuid;
use tracing::{info, warn};

use crate::Scheduler;
use crate::actor::SchedulerMsg;
use crate::unbuildable::Unbuildable;

const DELETE_MARK_CLEAR_RETRY_WAIT: Duration = Duration::from_secs(1);

fn aborted(evaluation_id: EvaluationId, marked: Result<MEvaluation, sea_orm::DbErr>) -> bool {
    match marked {
        Ok(evaluation) => evaluation.status == EvaluationStatus::Aborted,
        Err(e) => {
            warn!(error = %e, %evaluation_id, "failed to mark the evaluation aborted");
            false
        }
    }
}

impl Scheduler {
    pub(crate) async fn spawn_and_wait<T: Send + 'static>(
        &self,
        work: impl Future<Output = anyhow::Result<T>> + Send + 'static,
    ) -> anyhow::Result<T> {
        self.db.shutdown.spawn(work).await?
    }

    /// The abort button must not wait on the graph writer's queue. Only the shared builds the
    /// database abort moved are stopped. Shared builds still wanted by another evaluation keep
    /// running.
    pub async fn abort_evaluation(
        self: &Arc<Self>,
        evaluation: MEvaluation,
        aborted_by: Option<EvaluationAborter>,
    ) {
        let evaluation_id = evaluation.id;
        let scheduler = Arc::clone(self);
        let abort = self.spawn_and_wait(async move {
            let abort = EvaluationAbortReasonWithUserIdAndReplacementId::by_user(aborted_by);
            let marked = mark_evaluation_aborted(&scheduler.db, evaluation, abort).await;
            if !aborted(evaluation_id, marked) {
                return Ok(());
            }

            scheduler.log_aborted_jobs(evaluation_id, Vec::new()).await;
            let shutdown = scheduler.db.shutdown.clone();
            shutdown.spawn(async move {
                let shared_builds = scheduler
                    .abort_evaluation_shared_builds(evaluation_id, true)
                    .await;
                if !shared_builds.is_empty() {
                    let job_ids = shared_builds
                        .into_iter()
                        .map(crate::jobs::build_job_key)
                        .collect();
                    scheduler.cancel_jobs(evaluation_id, job_ids).await;
                }
                scheduler.refresh_pre_warm().await;
            });
            Ok(())
        });
        if let Err(e) = abort.await {
            warn!(error = %e, %evaluation_id, "The abort of an evaluation stopped before it ended.");
        }
    }

    pub async fn force_abort_evaluation(
        self: &Arc<Self>,
        evaluation: MEvaluation,
        aborted_by: Option<EvaluationAborter>,
    ) -> anyhow::Result<()> {
        let scheduler = Arc::clone(self);
        self.spawn_and_wait(async move {
            let evaluation_id = evaluation.id;
            scheduler.abort_evaluation(evaluation, aborted_by).await;
            scheduler
                .force_abort_evaluation_exec_jobs(evaluation_id)
                .await;
            Ok(())
        })
        .await
    }

    pub async fn abort_and_delete_evaluations(
        self: &Arc<Self>,
        ids: Vec<EvaluationId>,
        aborted_by: Option<EvaluationAborter>,
    ) -> anyhow::Result<()> {
        let scheduler = Arc::clone(self);
        self.spawn_and_wait(async move {
            let evaluations =
                gradient_db::evaluations::with_ids(&scheduler.db.worker_db, &ids).await?;
            for evaluation in evaluations {
                if !evaluation.status.is_active() {
                    continue;
                }
                let id = evaluation.id;
                let abort = EvaluationAbortReasonWithUserIdAndReplacementId::by_user(aborted_by);
                mark_evaluation_aborted(&scheduler.db, evaluation, abort).await?;
                scheduler.stop_aborted_evaluation(id, true).await;
                scheduler.force_abort_evaluation_exec_jobs(id).await;
            }
            scheduler
                .graph
                .gc(GcRequest::Evaluations { ids })
                .await
                .map_err(|failure| failure.error)?;
            Ok(())
        })
        .await
    }

    pub async fn abort_and_delete_task_or_project(
        self: &Arc<Self>,
        owner: ProductOwner,
        confirmed_sbom_count: u64,
        aborted_by: EvaluationAborter,
        audit: AuditLogWithEvents,
    ) -> anyhow::Result<Result<(), DeleteRefusal>> {
        let scheduler = Arc::clone(self);
        let run = Uuid::now_v7();
        let delete = async move {
            let tx = scheduler.db.worker_db.begin().await?;
            let server = scheduler.db.server_instance_id;
            let started =
                begin_delete_task_or_project(&tx, owner, confirmed_sbom_count, server, run).await?;
            if started.is_err() {
                return Ok(started);
            }
            tx.commit().await?;
            scheduler
                .abort_then_delete_task_or_project(owner, confirmed_sbom_count, aborted_by, audit)
                .await
        };
        self.delete_and_clear_mark_on_failure(owner, run, delete)
            .await
    }

    pub(crate) async fn delete_and_clear_mark_on_failure(
        self: &Arc<Self>,
        owner: ProductOwner,
        run: Uuid,
        delete: impl Future<Output = anyhow::Result<Result<(), DeleteRefusal>>> + Send + 'static,
    ) -> anyhow::Result<Result<(), DeleteRefusal>> {
        let scheduler = Arc::clone(self);
        self.spawn_and_wait(async move {
            let deleted = scheduler.spawn_and_wait(delete).await;
            if matches!(deleted, Ok(Ok(()))) {
                return deleted;
            }
            let db = scheduler.db.worker_db.clone();
            if let Err(error) = clear_failed_delete_fields(&db, owner, run).await {
                warn!(%error, ?owner, "The delete failed. The server didn't clear the delete mark in the database either. Retries happen every second. No one can delete or move this task or project. It also can't fetch new releases or publish SBOMs while the delete mark is in the database.");
                let shutdown = scheduler.db.shutdown.clone();
                scheduler.db.shutdown.spawn(async move {
                    loop {
                        tokio::select! {
                            () = shutdown.cancelled() => return,
                            () = tokio::time::sleep(DELETE_MARK_CLEAR_RETRY_WAIT) => {}
                        }
                        if clear_failed_delete_fields(&db, owner, run).await.is_ok() {
                            return;
                        }
                    }
                });
            }
            deleted
        })
        .await
    }

    async fn abort_then_delete_task_or_project(
        self: &Arc<Self>,
        owner: ProductOwner,
        confirmed_sbom_count: u64,
        aborted_by: EvaluationAborter,
        audit: AuditLogWithEvents,
    ) -> anyhow::Result<Result<(), DeleteRefusal>> {
        let db = &self.db.worker_db;
        let (tasks, workers) = match owner {
            ProductOwner::Task { task, .. } => (vec![task], Vec::new()),
            ProductOwner::Project(project) => {
                let tasks = gradient_db::tasks::of_projects(db, vec![project]).await?;
                let workers = worker_ids_for_project(db, project).await?;
                (tasks.iter().map(|task| task.id).collect(), workers)
            }
        };
        let evaluations = ids_of_tasks(db, &tasks).await?;
        self.abort_and_delete_evaluations(evaluations, Some(aborted_by))
            .await?;
        let used_by_releases = ids_of_tasks(db, &tasks).await?;
        let references = load_evaluation_reference_ids(db, &used_by_releases).await?;

        let tx = db.begin().await?;
        let deleted = delete_task_or_project_with_published_sboms(&tx, owner, confirmed_sbom_count)
            .await?
            .map(drop);
        if deleted.is_err() {
            return Ok(deleted);
        }
        audit.save(&tx).await?;
        tx.commit().await?;

        audit.log_and_emit(&self.db.events);
        let cleanup = GcRequest::CleanupDeletedEvaluations(references);
        if let Err(failure) = self.graph.gc(cleanup).await {
            warn!(error = %failure.error, ?owner, "The task or project was deleted, but the cleanup after its evaluations failed. Files of its jobs can remain in storage.");
        }
        for worker in &workers {
            self.request_reauth(worker).await;
        }
        Ok(deleted)
    }

    pub async fn stop_aborted_evaluation(&self, evaluation: EvaluationId, hard_abort: bool) {
        self.clean_up_after_evaluation_abort(evaluation).await;
        let shared_builds = self
            .abort_evaluation_shared_builds(evaluation, hard_abort)
            .await;

        self.cancel_evaluation_jobs(evaluation, &shared_builds)
            .await;
    }

    async fn clean_up_after_evaluation_abort(&self, evaluation: EvaluationId) {
        self.drop_import_waits(evaluation).await;
        self.drop_input_waits(&HashSet::from([evaluation])).await;
        let sharing =
            crate::build_time_longest_chain::remove_evaluation_and_return_sharing_evaluations(
                &self.critical_path_cache,
                evaluation,
            );
        crate::loops::update_pending_ranks(self, &sharing).await;
    }

    pub async fn abort_build(
        &self,
        evaluation: EvaluationId,
        shared_build: DerivationBuildId,
    ) -> anyhow::Result<Result<(), BuildRefusal>> {
        let abort = Transition::AbortBuild {
            evaluation,
            shared_build,
        };
        self.abort_then_stop_worker(evaluation, abort).await
    }

    pub async fn abort_build_for_all_evaluations(
        &self,
        evaluation: EvaluationId,
        shared_build: DerivationBuildId,
    ) -> anyhow::Result<Result<(), BuildRefusal>> {
        let abort = Transition::AbortBuildForAllEvaluations {
            evaluation,
            shared_build,
        };
        self.abort_then_stop_worker(evaluation, abort).await
    }

    /// Stop the worker only after the graph writer moved the shared build.
    async fn abort_then_stop_worker(
        &self,
        evaluation: EvaluationId,
        abort: Transition,
    ) -> anyhow::Result<Result<(), BuildRefusal>> {
        let scheduler = self.clone();
        self.spawn_and_wait(async move {
            let report = scheduler.graph.transition(abort).await?;
            if let Some(refusal) = report.refusal {
                return Ok(Err(refusal));
            }

            let job_ids = report
                .aborted_shared_builds
                .into_iter()
                .map(crate::jobs::build_job_key)
                .collect();
            scheduler.cancel_jobs(evaluation, job_ids).await;
            Ok(Ok(()))
        })
        .await
    }

    pub async fn stop_job(
        &self,
        assignment: DispatchedJobId,
        job_id: String,
    ) -> anyhow::Result<()> {
        let canceled = self
            .call(|reply| SchedulerMsg::CancelJobs {
                job_ids: vec![job_id.clone()],
                reply,
            })
            .await?;
        self.abort_dropped_dispatches(&canceled.removed_member_dispatches)
            .await;
        if let Some((worker_id, job_id)) = canceled.aborted_worker_jobs.first() {
            info!(%worker_id, %job_id, "sent AbortJob to worker");
            return Ok(());
        }
        let requested =
            gradient_db::cross_instance_worker_commands::request_abort_on_other_instances(
                &self.db.worker_db,
                std::slice::from_ref(&job_id),
                self.db.server_instance_id,
            )
            .await?;
        if requested > 0 {
            self.notify_requested_aborts(Ok(requested)).await;
            return Ok(());
        }

        gradient_db::scheduling::assignment_record::abandon_open_assignment(
            &self.db.worker_db,
            assignment,
        )
        .await?;
        Ok(())
    }

    pub async fn retry_build(
        &self,
        evaluation: EvaluationId,
        shared_build: DerivationBuildId,
    ) -> anyhow::Result<Result<(), BuildRefusal>> {
        if self
            .active_or_held_job(&crate::jobs::build_job_key(shared_build))
            .await
            .is_some()
        {
            return Ok(Err(BuildRefusal::WorkerStillStopping));
        }

        let report = self
            .graph
            .transition(Transition::RetryBuild {
                evaluation,
                shared_build,
            })
            .await?;
        Ok(report.refusal.map_or(Ok(()), Err))
    }

    pub(crate) async fn abort_unbuildable_evaluation(&self, unbuildable: Unbuildable) {
        let evaluation_id = unbuildable.evaluation.id;
        let abort = EvaluationAbortReasonWithUserIdAndReplacementId::because(
            AbortReason::NoConnectedWorkerCanBuildRequiredSystems,
        );
        match abort_waiting_evaluation_if_unchanged(&self.db, unbuildable.evaluation, abort).await {
            Ok(Some(_)) => {}
            Ok(None) => return,
            Err(e) => {
                warn!(error = %e, %evaluation_id, "failed to mark the evaluation aborted");
                return;
            }
        }

        info!(%evaluation_id, unmet = ?unbuildable.unmet, "aborting evaluation: no connected worker provides its systems");
        EvaluationWarning::NoWorker {
            unmet: &unbuildable.unmet,
        }
        .report(&self.db.worker_db, evaluation_id)
        .await;

        let shared_builds = self
            .abort_evaluation_shared_builds(evaluation_id, true)
            .await;
        self.log_aborted_jobs(evaluation_id, shared_builds).await;
    }

    pub(crate) async fn abort_evaluation_if_failed(&self, evaluation: EvaluationId) {
        match by_id::<EEvaluation, _>(&self.db.worker_db, evaluation).await {
            Ok(Some(row)) if row.status == EvaluationStatus::Failed => {
                self.abort_failed_evaluation(evaluation).await;
            }
            Ok(_) => {}
            Err(e) => {
                warn!(error = %e, evaluation_id = %evaluation, "Loading the evaluation failed after the job assignment failed. Builds of the failed evaluation can still run.");
            }
        }
    }

    pub(crate) async fn abort_failed_evaluation(&self, evaluation: EvaluationId) {
        let shared_builds = self
            .send_abort_transition_and_cancel_jobs(
                evaluation,
                Transition::AbortEvaluationBuildJobs { evaluation },
            )
            .await;
        self.log_aborted_jobs(evaluation, shared_builds).await;
    }

    pub(crate) async fn abort_evaluation_shared_builds(
        &self,
        evaluation: EvaluationId,
        hard: bool,
    ) -> Vec<DerivationBuildId> {
        self.send_abort_transition_and_cancel_jobs(
            evaluation,
            Transition::AbortEvaluationSharedBuilds { evaluation, hard },
        )
        .await
    }

    pub async fn force_abort_evaluation_exec_jobs(&self, evaluation: EvaluationId) {
        self.send_abort_transition_and_cancel_jobs(
            evaluation,
            Transition::ForceAbortEvaluationExecJobs { evaluation },
        )
        .await;
    }

    async fn send_abort_transition_and_cancel_jobs(
        &self,
        evaluation: EvaluationId,
        abort: Transition,
    ) -> Vec<DerivationBuildId> {
        match self.graph.transition(abort).await {
            Ok(report) => {
                if let Err(e) = self.stop_exec_jobs(&report.deferred_abort_exec_jobs).await {
                    warn!(error = %e, evaluation_id = %evaluation, "asking exec jobs to stop at their phase end failed");
                }
                let keys: Vec<String> = report
                    .aborted_exec_jobs
                    .iter()
                    .copied()
                    .map(crate::jobs::exec_job_key)
                    .chain(
                        report
                            .aborted_continuations
                            .iter()
                            .copied()
                            .map(crate::jobs::continuation_job_key),
                    )
                    .collect();
                if !keys.is_empty() {
                    self.cancel_jobs(evaluation, keys).await;
                }
                report.aborted_shared_builds
            }
            Err(e) => {
                warn!(error = %e, evaluation_id = %evaluation, "aborting the evaluation's shared builds did not reach the graph writer");
                Vec::new()
            }
        }
    }

    async fn log_aborted_jobs(
        &self,
        evaluation_id: EvaluationId,
        shared_builds: Vec<DerivationBuildId>,
    ) {
        for (worker_id, job_id) in self
            .abort_evaluation_jobs(evaluation_id, shared_builds)
            .await
        {
            info!(%worker_id, %job_id, %evaluation_id, "sent AbortJob to worker");
        }
    }

    /// A later report from the worker is finding no job and changing nothing.
    pub async fn reap_overdue_aborts(&self, grace: Duration) -> Vec<String> {
        let reaped: Vec<(String, DispatchedJobId, crate::jobs::PendingJob)> = self
            .call(|reply| SchedulerMsg::ReapOverdueAborts { grace, reply })
            .await
            .unwrap_or_default();
        if reaped.is_empty() {
            return Vec::new();
        }
        let dropped: Vec<(String, DispatchedJobId)> = reaped
            .iter()
            .map(|(job_id, assignment, _)| (job_id.clone(), *assignment))
            .collect();
        self.abort_dropped_dispatches(&dropped).await;
        for evaluation in reaped
            .iter()
            .filter_map(|(_, _, job)| job.evaluation_id_with_batch_save_failure())
        {
            self.abort_failed_evaluation(evaluation).await;
        }
        let reaped: Vec<String> = dropped.into_iter().map(|(job_id, _)| job_id).collect();
        warn!(jobs = ?reaped, grace_secs = grace.as_secs(), "worker never confirmed the abort; job dropped");
        reaped
    }

    pub(crate) async fn abort_dropped_dispatches(&self, dropped: &[(String, DispatchedJobId)]) {
        if dropped.is_empty() {
            return;
        }
        let assignments: Vec<DispatchedJobId> = dropped.iter().map(|(_, id)| *id).collect();
        let closed = abandon_open_assignments(&self.db.worker_db, &assignments)
            .await
            .unwrap_or_else(|e| {
                warn!(error = %e, "failed to close the dispatch rows of dropped jobs");
                Vec::new()
            });
        let mut closed_builds = Vec::new();
        for (job_id, _) in dropped {
            if self.cluster.book.attempt_of(job_id).await.is_none() {
                if shared_build_of_key(job_id).is_some() && closed.contains(job_id) {
                    closed_builds.push(job_id.clone());
                }
                continue;
            }
            let report = crate::cluster::MemberReport::Aborted { job: None };
            if let Err(e) = Box::pin(self.on_cluster_member_closed(job_id, report)).await {
                warn!(error = %e, %job_id, "settling a dropped cluster member failed");
            }
        }
        crate::build::requeue_closed_keys(
            &self.db,
            &self.graph,
            &closed_builds,
            &Default::default(),
            OrphanCause::AssignmentNotAccepted,
        )
        .await;
    }

    pub async fn abort_evaluation_jobs(
        &self,
        evaluation_id: EvaluationId,
        aborted_shared_builds: Vec<DerivationBuildId>,
    ) -> Vec<(String, String)> {
        self.clean_up_after_evaluation_abort(evaluation_id).await;
        let shared_build_keys: Vec<String> = aborted_shared_builds
            .iter()
            .copied()
            .map(crate::jobs::build_job_key)
            .collect();
        let canceled: crate::actor::CanceledJobs = self
            .call(|reply| SchedulerMsg::AbortEvaluation {
                evaluation_id,
                aborted_shared_builds,
                reply,
            })
            .await
            .unwrap_or_default();
        self.abort_dropped_dispatches(&canceled.removed_member_dispatches)
            .await;
        let requested =
            gradient_db::cross_instance_worker_commands::request_abort_on_other_instance_dispatches(
                &self.db.worker_db,
                evaluation_id,
                &shared_build_keys,
                self.db.server_instance_id,
            )
            .await;
        self.notify_requested_aborts(requested).await;
        canceled.aborted_worker_jobs
    }

    pub async fn abort_job(&self, worker_id: &str, job_id: String, reason: String) -> bool {
        let worker = worker_id.to_owned();
        self.call(|reply| SchedulerMsg::AbortJob {
            worker,
            job_id,
            reason,
            reply,
        })
        .await
        .unwrap_or(false)
    }
}
