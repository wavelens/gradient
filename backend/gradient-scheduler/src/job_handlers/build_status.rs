/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use chrono::NaiveDateTime;
use gradient_db::graph::can_start::{ParentWithPendingInputs, find_startable_parent_builds};
use gradient_db::lookup::{by_id, by_ids};
use tracing::{info, warn};

use gradient_db::DbContext;
use gradient_db::evaluations::compute_pipeline::{
    RequestedResultsPresence, all_step_results_stored, record_uncached_path,
};
use gradient_db::scheduling::assignment_record::{
    SbomJobKeyParts, count_sbom_job_worker_assignments, exec_job_of_continuation_key,
    finish_dispatched_job, sbom_outputs_job_of_key,
};
use gradient_db::scheduling::build_input_closure::ClosureQueryRow;
use gradient_db::status::{
    EvaluationFailure, update_evaluation_status, update_evaluation_status_with_error,
};
use gradient_entity::build::BuildStatus;
use gradient_entity::dispatched_job::DispatchedJobOutcome;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::exec_job_attempt::AttemptEndReason;
use gradient_graph::{
    BuildCompleted, BuildStart, ContinuationOutcome, FailedBuildDispatchReport, QueuedBuildOutput,
    SubstituteLog, Transition,
};
use gradient_types::*;
use gradient_wire::types::{BuildFailureKind, BuildMetrics, BuildOutput, FlakeSource, FlakeStep};

use super::timeline::failed_job_outcome;
use crate::actor::{AcceptedBuildOutput, BuildBeforeInputStorage, SchedulerMsg};
use crate::cluster::{Failure, MemberReport};
use crate::exec_secrets::SecretResolutionError;
use crate::jobs::{PendingComputeJob, PendingEvalJob, PendingJob, parse_eval_job_key};
use crate::uncommitted_job_assignments::WorkerUncommittedBuilds;
use crate::{ReportedTimeline, Scheduler};

const SBOM_OUTPUTS_JOB_MAX_ATTEMPTS: u64 = 3;

pub(crate) const fn sbom_outputs_job_attempts_used_up(attempts: u64) -> bool {
    attempts >= SBOM_OUTPUTS_JOB_MAX_ATTEMPTS
}

pub(crate) async fn fail_sbom_evaluation(
    db: &DbContext,
    evaluation: EvaluationId,
    failure: &EvaluationFailure<'_>,
) -> Result<()> {
    let evaluation = by_id::<EEvaluation, _>(&db.worker_db, evaluation).await?;
    if let Some(evaluation) = evaluation.filter(|e| !e.status.is_terminal()) {
        update_evaluation_status_with_error(db, evaluation, EvaluationStatus::Failed, failure)
            .await?;
    }
    Ok(())
}

const MAX_BUILD_PRODUCTS_PER_REPORT: usize = 1_000;

const DEPENDENCY_CHAIN_BUILDS_IN_ADVANCE: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchedJobCompletion {
    pub dispatched_job: DispatchedJobId,
    pub received_at: NaiveDateTime,
}

fn failure_kind_for_retry(job: &PendingEvalJob, reported: BuildFailureKind) -> BuildFailureKind {
    let reads_descriptions = job
        .job
        .steps
        .iter()
        .any(|step| matches!(step, FlakeStep::EvaluateDependencyDescriptions(_)));
    let is_from_stored_source = matches!(job.job.source, FlakeSource::Cached { .. });
    match reported {
        BuildFailureKind::Permanent | BuildFailureKind::InputsUnavailable
            if reads_descriptions && is_from_stored_source =>
        {
            BuildFailureKind::Transient
        }
        kind => kind,
    }
}

impl Scheduler {
    pub async fn handle_build_status_update(&self, build_id_str: &str, worker_id: &str) {
        if sbom_outputs_job_of_key(build_id_str).is_some() {
            return;
        }
        let derivation_build = match build_id_str.parse::<DerivationBuildId>() {
            Ok(id) => id,
            Err(_) => {
                warn!(%build_id_str, "invalid derivation_build in Building update");
                return;
            }
        };

        let job_id = crate::jobs::build_job_key(derivation_build);
        let Some((dispatched_job, build)) = self.active_build_dispatch(worker_id, &job_id).await
        else {
            warn!(%derivation_build, %worker_id, "Building update without an active dispatch of this worker");
            return;
        };

        self.graph.queue_build_context(BuildStart {
            dispatched_job,
            substitute: build.substitute,
            build_context: build.build_context(),
        });
    }

    async fn active_build_dispatch(
        &self,
        worker_id: &str,
        job_id: &str,
    ) -> Option<(DispatchedJobId, PendingComputeJob)> {
        let (worker, job_id) = (worker_id.to_owned(), job_id.to_owned());
        self.call(|reply| SchedulerMsg::ActiveBuildDispatch {
            worker,
            job_id,
            reply,
        })
        .await
        .ok()
        .flatten()
    }

    async fn request_limited_build_metrics(
        &self,
        worker_id: &str,
        job_id: &str,
        metrics: Option<BuildMetrics>,
        dispatched_core_count: Option<u32>,
    ) -> Result<Option<BuildMetrics>> {
        let Some(metrics) = metrics else {
            return Ok(None);
        };
        let (worker, job_id) = (worker_id.to_owned(), job_id.to_owned());
        let limited = self
            .call(|reply| {
                SchedulerMsg::LimitReportedBuildMetricsToWorkerAdvertisedRamAndCoreCount {
                    worker,
                    job_id,
                    metrics,
                    reply,
                }
            })
            .await?;
        Ok(Some(BuildMetrics {
            build_cores: limited
                .build_cores
                .map(|cores| dispatched_core_count.map_or(cores, |sent| cores.min(sent))),
            ..limited
        }))
    }

    pub async fn handle_build_output(
        &self,
        worker_id: &str,
        job_id: &str,
        mut outputs: Vec<BuildOutput>,
        metrics: Option<BuildMetrics>,
        substituted: bool,
        used_compile_cache: bool,
    ) -> Result<()> {
        if sbom_outputs_job_of_key(job_id).is_some() {
            return Ok(());
        }
        let (worker, job) = (worker_id.to_owned(), job_id.to_owned());
        let accepted = self
            .call(|reply| SchedulerMsg::AcceptFirstActiveBuildOutputReport {
                worker,
                job_id: job,
                reply,
            })
            .await?;
        let Some((shared_build, accepted)) =
            accepted.and_then(|accepted| Some((accepted.build.derivation_build?, accepted)))
        else {
            warn!(%worker_id, %job_id, "Ignoring a second report for a dispatch, or build output when this worker has no active dispatch.");
            return Ok(());
        };
        let AcceptedBuildOutput {
            dispatched_job,
            build,
            mut worker_builds,
        } = accepted;
        let metrics = self
            .request_limited_build_metrics(worker_id, job_id, metrics, build.job.build.build_cores)
            .await?;
        remove_unstorable_build_products(job_id, &mut outputs);
        let output_paths: Vec<String> = outputs
            .iter()
            .map(|output| output.store_path.clone())
            .collect();
        let recorded = self
            .graph
            .queue_build_output(QueuedBuildOutput {
                shared_build,
                dispatched_job,
                outputs,
                metrics,
                substituted,
                used_compile_cache,
                other_derivations_on_worker: worker_builds
                    .builds_by_derivation
                    .keys()
                    .copied()
                    .collect(),
            })
            .await;
        let logs = match recorded {
            Ok(reply) => {
                let parents = worker_builds.assign_parents(
                    reply.parent_builds_ready_to_assign,
                    build.derivation,
                    usize::MAX,
                );
                let chain_continues = !worker_builds.waiting_behind(build.derivation).is_empty();
                self.assign_parents_during_upload(
                    worker_id,
                    build.derivation,
                    output_paths.clone(),
                    parents,
                    &worker_builds,
                )
                .await;
                if chain_continues {
                    self.assign_next_builds(
                        worker_id,
                        build.derivation,
                        output_paths,
                        worker_builds,
                    );
                }
                reply.substitute_logs
            }
            Err(e) => {
                self.cast(
                    SchedulerMsg::UndoBuildOutputReportAcceptanceAfterBuildGraphRecordFailure {
                        worker: worker_id.to_owned(),
                        job_id: job_id.to_owned(),
                        assignment_id: dispatched_job,
                    },
                )
                .await?;
                return Err(e);
            }
        };
        if logs.is_empty() {
            return Ok(());
        }
        crate::build_time_longest_chain::remove_finished_derivation_from_cache(
            &self.critical_path_cache,
            build.derivation,
        );
        self.fetch_substitute_logs(logs);
        Ok(())
    }

    async fn assign_parents_during_upload(
        &self,
        reporting_worker: &str,
        reported: DerivationId,
        reported_output_paths: Vec<String>,
        parents: Vec<ParentWithPendingInputs>,
        worker_builds: &WorkerUncommittedBuilds,
    ) {
        if parents.is_empty() {
            return;
        }
        let parent_build_ids: Vec<DerivationBuildId> = parents
            .iter()
            .map(|parent| parent.derivation_build)
            .collect();
        let mut build_jobs: HashMap<String, PendingComputeJob> = match self
            .load_created_build_jobs(&parent_build_ids)
            .await
        {
            Ok(jobs) => jobs.into_iter().collect(),
            Err(e) => {
                warn!(error = %e, "Failed to load parent builds and assign them during the input upload");
                return;
            }
        };
        let parent_derivations: Vec<DerivationId> =
            build_jobs.values().map(|job| job.derivation).collect();
        let Some(input_closure_rows) = self
            .read_committed_input_closures(&parent_derivations)
            .await
        else {
            return;
        };
        let mut rows_by_build: HashMap<DerivationId, Vec<ClosureQueryRow>> = HashMap::new();
        for row in input_closure_rows {
            rows_by_build.entry(row.build).or_default().push(row);
        }
        let input_job_ids_by_derivation = worker_builds.input_job_ids_by_derivation(&parents);
        let builds = parents
            .into_iter()
            .filter_map(|parent| {
                let job_id = crate::jobs::build_job_key(parent.derivation_build);
                Some(BuildBeforeInputStorage {
                    build: build_jobs.remove(&job_id)?,
                    input_closure_rows: rows_by_build
                        .remove(&parent.derivation)
                        .unwrap_or_default(),
                    parent,
                })
            })
            .collect();
        if let Err(e) = self
            .cast(SchedulerMsg::AssignDuringUpload {
                reporting_worker: reporting_worker.to_owned(),
                builds,
                input_job_ids_by_derivation,
                reported,
                reported_output_paths,
            })
            .await
        {
            warn!(error = %e, "Failed to send parent builds to the scheduler for assignment during the input upload");
        }
    }

    fn assign_next_builds(
        &self,
        worker: &str,
        reported: DerivationId,
        output_paths: Vec<String>,
        worker_builds: WorkerUncommittedBuilds,
    ) {
        let scheduler = self.clone();
        let worker = worker.to_owned();
        self.db.shutdown.spawn(async move {
            if let Err(e) = scheduler
                .assign_builds_in_advance(worker, reported, output_paths, worker_builds)
                .await
            {
                warn!(error = %e, "Failed to assign the next builds of a dependency chain in advance");
            }
        });
    }

    async fn assign_builds_in_advance(
        &self,
        worker: String,
        reported: DerivationId,
        output_paths: Vec<String>,
        mut worker_builds: WorkerUncommittedBuilds,
    ) -> Result<()> {
        let waiting = worker_builds.waiting_behind(reported);
        if waiting.is_empty() || waiting.len() > DEPENDENCY_CHAIN_BUILDS_IN_ADVANCE / 2 {
            return Ok(());
        }
        let free = DEPENDENCY_CHAIN_BUILDS_IN_ADVANCE - waiting.len();
        let mut next_builds: Vec<ParentWithPendingInputs> = Vec::new();
        let mut inputs = worker_builds.filter_without_waiting_next(waiting);
        while !inputs.is_empty() && next_builds.len() < free {
            let on_worker: Vec<DerivationId> =
                worker_builds.builds_by_derivation.keys().copied().collect();
            let parents =
                find_startable_parent_builds(&self.db.worker_db, &inputs, &on_worker).await?;
            let assigned =
                worker_builds.assign_parents(parents, reported, free - next_builds.len());
            inputs = worker_builds
                .filter_without_waiting_next(assigned.iter().map(|parent| parent.derivation));
            next_builds.extend(assigned);
        }
        self.assign_parents_during_upload(
            &worker,
            reported,
            output_paths,
            next_builds,
            &worker_builds,
        )
        .await;
        Ok(())
    }

    async fn load_created_build_jobs(
        &self,
        build_ids: &[DerivationBuildId],
    ) -> Result<Vec<(String, PendingComputeJob)>> {
        let created_builds: Vec<MDerivationBuild> =
            by_ids::<EDerivationBuild, _>(&self.db.worker_db, build_ids)
                .await?
                .into_values()
                .filter(|build| build.status == BuildStatus::Created)
                .collect();
        crate::loops::pending_build_jobs(self, created_builds).await
    }

    pub fn fetch_substitute_logs(&self, logs: Vec<SubstituteLog>) {
        if logs.is_empty() {
            return;
        }
        for log in logs {
            self.spawn_substituted_build_log_fetch(log);
        }
        self.build_kick.kick();
    }

    pub async fn handle_job_completed(
        &self,
        worker_id: &str,
        job_id: &str,
        dispatched_job: DispatchedJobId,
        report: ReportedTimeline,
    ) -> Result<()> {
        let job_completion = DispatchedJobCompletion {
            dispatched_job,
            received_at: report.received_at,
        };
        let failure = (drop_needs_new_attempt(job_id)
            && self
                .shards_taken_after_drop
                .has_dropped_result(worker_id, job_id))
        .then(|| Failure {
            error: "The server failed to apply some of the worker's evaluation results.".into(),
            kind: BuildFailureKind::Transient,
            missing_paths: Vec::new(),
        });
        let outcome = match &failure {
            Some(failure) => failed_job_outcome(failure.kind),
            None => DispatchedJobOutcome::Completed,
        };
        self.enqueue_job_timeline(dispatched_job, outcome, report);
        let worker = worker_id.to_owned();
        let released = self
            .call(|reply| SchedulerMsg::Release {
                worker,
                job_id: job_id.to_owned(),
                reply,
            })
            .await?;
        let Some(job) = released.job else {
            warn!(%job_id, "job_completed for unknown job");
            return Ok(());
        };
        if self.cluster.book.attempt_of(job_id).await.is_some()
            && !crate::jobs::is_fetch_only_job(&job)
        {
            let member_report = match failure {
                Some(failure) => MemberReport::from_failure(job, dispatched_job, failure),
                None => MemberReport::Completed {
                    job,
                    job_completion,
                },
            };
            return Box::pin(self.on_cluster_member_closed(job_id, member_report)).await;
        }
        self.shards_taken_after_drop.clear_job_results(job_id);
        if let Some(failure) = failure {
            return self.settle_failed(job, &failure, None).await;
        }

        self.settle_completed(job, job_completion, released.worker_idle)
            .await
    }

    async fn close_dispatched_job_row_unless_build(
        &self,
        job: &PendingJob,
        job_completion: &DispatchedJobCompletion,
    ) {
        if job.derivation_build().is_none()
            && let Err(e) = finish_dispatched_job(
                &self.db.worker_db,
                job_completion.dispatched_job,
                job_completion.received_at,
                DispatchedJobOutcome::Completed,
            )
            .await
        {
            warn!(dispatch = %job_completion.dispatched_job, error = %e, "Failed to close the dispatch row for a completed job. The writer of the job timeline can close that row later.");
        }
    }

    pub(crate) async fn settle_completed(
        &self,
        job: PendingJob,
        job_completion: DispatchedJobCompletion,
        worker_idle: bool,
    ) -> Result<()> {
        self.close_dispatched_job_row_unless_build(&job, &job_completion)
            .await;
        if let PendingJob::Eval(PendingEvalJob {
            derivation_batch_save_failure_message: Some(error),
            ..
        }) = &job
        {
            let failure = crate::cluster::Failure {
                error: error.clone(),
                kind: BuildFailureKind::Permanent,
                missing_paths: Vec::new(),
            };
            return self.settle_failed(job, &failure, None).await;
        }
        match job {
            PendingJob::Eval(PendingEvalJob {
                continuation: Some(exec_job),
                ..
            }) => {
                self.end_continuation(exec_job, ContinuationOutcome::Done)
                    .await
            }
            PendingJob::Eval(j) => {
                // The job of a reattached worker is rebuilt from the evaluation and names every step.
                let only_fetched = crate::jobs::is_fetch_only(&j.job)
                    || by_id::<EEvaluation, _>(&self.db.worker_db, j.evaluation_id)
                        .await?
                        .is_some_and(|e| e.status == EvaluationStatus::Fetching);
                if only_fetched {
                    return self.queue_fetched_evaluation(j.evaluation_id).await;
                }

                self.fold_eval_stats(j.evaluation_id, j.task_id, true).await;
                let r = self.complete_eval_stream(j.evaluation_id).await;
                if worker_idle {
                    self.build_kick.kick();
                }

                r
            }
            PendingJob::Compute(j) => {
                let Some(shared_build) = j.derivation_build else {
                    return self.on_sbom_outputs_job_complete(&j).await;
                };
                let substitute_log = self
                    .graph
                    .queue_build_result(BuildCompleted {
                        shared_build,
                        dispatched_job: job_completion.dispatched_job,
                        received_at: job_completion.received_at,
                    })
                    .await?;
                if let Some(log) = substitute_log {
                    self.spawn_substituted_build_log_fetch(log);
                }
                crate::build_time_longest_chain::remove_finished_derivation_from_cache(
                    &self.critical_path_cache,
                    j.derivation,
                );
                if worker_idle || self.has_import_waits().await {
                    self.build_kick.kick();
                }

                Ok(())
            }
            PendingJob::Exec(j) => {
                super::exec_status::end_attempt(&self.graph, &j, AttemptEndReason::Completed, None)
                    .await
            }
        }
    }

    async fn on_sbom_outputs_job_complete(&self, job: &PendingComputeJob) -> Result<()> {
        let key = job.job_key();
        let Some(parts) = sbom_outputs_job_of_key(&key) else {
            warn!(%key, "invalid key of an SBOM job");
            return Ok(());
        };
        let stored = all_step_results_stored(
            &self.db.worker_db,
            job.project_id,
            &parts.store_hash,
            &job.job.steps,
        )
        .await;
        match stored {
            Ok(RequestedResultsPresence::AllStored) => Ok(()),
            Ok(RequestedResultsPresence::NoTrustedCopy) => {
                info!(evaluation_id = %job.evaluation_id, store_hash = %parts.store_hash, "Cache cleanup deleted the stored copy of this store path before the worker finished the job.");
                self.end_or_requeue_sbom_attempt(job, &parts, None).await
            }
            Ok(RequestedResultsPresence::SomeMissing) => {
                let error = "The worker finished the job, but it did not report every requested result for the derivation outputs.";
                self.end_or_requeue_sbom_attempt(job, &parts, Some(error.to_owned()))
                    .await
            }
            Err(e) => {
                warn!(evaluation_id = %job.evaluation_id, derivation = %job.derivation, error = %e, "Unable to determine whether the worker reported all requested results for the derivation outputs.");
                Ok(())
            }
        }
    }

    async fn on_sbom_outputs_job_failure(
        &self,
        job: &PendingComputeJob,
        failure: &Failure,
    ) -> Result<()> {
        if matches!(
            failure.kind,
            BuildFailureKind::Aborted | BuildFailureKind::Canceled
        ) {
            return Ok(());
        }
        let is_final = matches!(
            failure.kind,
            BuildFailureKind::Permanent | BuildFailureKind::Timeout
        );
        let parts = sbom_outputs_job_of_key(&job.job_key()).filter(|_| !is_final);
        let Some(parts) = parts else {
            let failure = EvaluationFailure::ReportedByWorker(&failure.error);
            return fail_sbom_evaluation(&self.db, job.evaluation_id, &failure).await;
        };
        let is_in_no_cache = matches!(
            failure.kind,
            BuildFailureKind::InputsUnavailable | BuildFailureKind::SubstituteUnavailable
        );
        let error = (!is_in_no_cache).then(|| failure.error.clone());
        self.end_or_requeue_sbom_attempt(job, &parts, error).await
    }

    async fn end_or_requeue_sbom_attempt(
        &self,
        job: &PendingComputeJob,
        parts: &SbomJobKeyParts,
        error: Option<String>,
    ) -> Result<()> {
        let db = &self.db.worker_db;
        match count_sbom_job_worker_assignments(db, &job.job_key()).await {
            Ok(attempts) if sbom_outputs_job_attempts_used_up(attempts.ended_by_worker) => {}
            Ok(_) => return Ok(()),
            Err(e) => {
                warn!(evaluation_id = %job.evaluation_id, derivation = %job.derivation, error = %e, "Failed to count previous attempts for the SBOM evaluation job.");
                return Ok(());
            }
        }
        if let Some(error) = error {
            let failure = EvaluationFailure::ReportedByWorker(&error);
            return fail_sbom_evaluation(&self.db, job.evaluation_id, &failure).await;
        }
        info!(evaluation_id = %job.evaluation_id, store_hash = %parts.store_hash, "No cache offered this store path. The SBOM evaluation continues without that path.");
        record_uncached_path(db, parts.evaluation, &parts.store_hash)
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn fail_evaluation_permanently(
        &self,
        evaluation: EvaluationId,
        error: String,
    ) -> Result<()> {
        self.graph
            .transition(Transition::EvalFailed {
                evaluation,
                error,
                kind: BuildFailureKind::Permanent,
                missing_paths: Vec::new(),
            })
            .await
            .map(|_| ())
    }

    pub(crate) async fn send_transition_and_fetch_substitute_log(
        &self,
        transition: Transition,
    ) -> Result<()> {
        let report = self.graph.transition(transition).await?;
        if let Some(log) = report.substitute_log {
            self.spawn_substituted_build_log_fetch(log);
        }

        Ok(())
    }

    fn spawn_substituted_build_log_fetch(&self, log: SubstituteLog) {
        let db = self.db.clone();
        self.db.shutdown.spawn(async move {
            if let Err(e) = crate::log_substitution::substitute_log(
                db,
                log.shared_build,
                log.derivation,
                log.drv_path,
            )
            .await
            {
                warn!(error = %e, shared_build = %log.shared_build, "substitute log fetch failed");
            }
        });
    }

    pub async fn handle_job_failed(
        &self,
        worker_id: &str,
        job_id: &str,
        dispatched_job: DispatchedJobId,
        failure: Failure,
        metrics: Option<BuildMetrics>,
        report: ReportedTimeline,
    ) -> Result<()> {
        let received_at = report.received_at;
        let outcome = failed_job_outcome(failure.kind);
        self.enqueue_job_timeline(dispatched_job, outcome, report);
        let worker = worker_id.to_owned();
        let released = self
            .call(|reply| SchedulerMsg::Release {
                worker,
                job_id: job_id.to_owned(),
                reply,
            })
            .await?;
        let Some(job) = released.job else {
            warn!(%job_id, "job_failed for unknown job");
            return Ok(());
        };
        let out_of_memory = metrics.as_ref().is_some_and(|metrics| metrics.oom_killed);
        if failure.kind == BuildFailureKind::Transient && !out_of_memory {
            self.cast(SchedulerMsg::RecordFailedWorker {
                worker: worker_id.to_owned(),
                job_id: job_id.to_owned(),
            })
            .await?;
        }
        if let Some((_, build)) = job.derivation_build_job() {
            self.cast(SchedulerMsg::CancelInputAssignments {
                input: build.derivation,
            })
            .await?;
        }
        if failure.kind == BuildFailureKind::InputsUnavailable && !failure.missing_paths.is_empty()
        {
            let graph = Arc::clone(&self.graph);
            let store_paths = failure.missing_paths.clone();
            self.db.shutdown.spawn(async move {
                if let Err(e) = graph.check_and_repair_store_paths(&store_paths).await {
                    warn!(error = %e, "check of reported stored paths failed");
                }
            });
        }
        if self.cluster.book.attempt_of(job_id).await.is_some() {
            return Box::pin(self.on_cluster_member_closed(
                job_id,
                MemberReport::from_failure(job, dispatched_job, failure),
            ))
            .await;
        }
        self.shards_taken_after_drop.clear_job_results(job_id);

        let Some((_, build)) = job.derivation_build_job() else {
            return self.settle_failed(job, &failure, None).await;
        };
        let metrics = self
            .request_limited_build_metrics(worker_id, job_id, metrics, build.job.build.build_cores)
            .await?;
        let dispatch_that_reported_failure = FailedBuildDispatchReport {
            dispatched_job,
            received_at,
            outcome,
            substitute: build.substitute,
            build_context: build.build_context(),
            metrics,
            max_memory_mb: released.max_memory_mb,
        };
        self.settle_failed(job, &failure, Some(dispatch_that_reported_failure))
            .await
    }

    pub(crate) async fn settle_failed(
        &self,
        job: PendingJob,
        failure: &Failure,
        dispatch_that_reported_failure: Option<FailedBuildDispatchReport>,
    ) -> Result<()> {
        let failed_report_evaluation_id = job.evaluation_id_with_batch_save_failure();
        let settled = match job {
            PendingJob::Eval(PendingEvalJob {
                continuation: Some(exec_job),
                ..
            }) => {
                self.end_continuation(exec_job, continuation_outcome(failure))
                    .await
            }
            PendingJob::Eval(j) => {
                self.fold_eval_stats(j.evaluation_id, j.task_id, false)
                    .await;
                let error = if j.flake_fetch_needs_secrets
                    && !j.allows_project_credentials_and_privileged_actions
                {
                    format!(
                        "{}\n{}",
                        failure.error,
                        SecretResolutionError::ProjectGitCredentialsWithheldForUnapprovedForkPullRequest
                    )
                } else {
                    failure.error.clone()
                };
                let r = self
                    .graph
                    .transition(Transition::EvalFailed {
                        evaluation: j.evaluation_id,
                        error,
                        kind: failure_kind_for_retry(&j, failure.kind),
                        missing_paths: failure.missing_paths.clone(),
                    })
                    .await
                    .map(|_| ());
                self.build_kick.kick();
                r
            }
            PendingJob::Compute(j) => match j.derivation_build {
                None => self.on_sbom_outputs_job_failure(&j, failure).await,
                Some(shared_build) => {
                    let r = self
                        .graph
                        .transition(Transition::BuildFailed {
                            shared_build,
                            error: failure.error.clone(),
                            log_banner: gradient_sources::strip_nix_log_tail(&failure.error),
                            kind: failure.kind,
                            missing_paths: failure.missing_paths.clone(),
                            dispatch_that_reported_failure,
                        })
                        .await
                        .map(|_| ());
                    if self.has_import_waits().await {
                        self.build_kick.kick();
                    }

                    r
                }
            },
            PendingJob::Exec(j) if j.assignment.is_none() => self
                .graph
                .transition(Transition::FailExecJob {
                    exec_job: j.exec_job,
                    message: failure.error.clone(),
                })
                .await
                .map(|_| ()),
            PendingJob::Exec(j) => {
                let reason =
                    super::exec_status::attempt_end_reason(failure.kind, j.image_path.is_some());
                super::exec_status::end_attempt(
                    &self.graph,
                    &j,
                    reason,
                    Some(failure.error.clone()),
                )
                .await
            }
        };
        if let Some(evaluation) = failed_report_evaluation_id {
            self.abort_failed_evaluation(evaluation).await;
        }
        settled
    }

    pub(crate) async fn queue_fetched_evaluation(&self, evaluation: EvaluationId) -> Result<()> {
        let Some(eval) = by_id::<EEvaluation, _>(&self.db.worker_db, evaluation).await? else {
            return Ok(());
        };
        if eval.flake_source.is_none() {
            warn!(evaluation_id = %evaluation, "fetch-only job reported no flake_source; failing eval");
            return self
                .fail_evaluation_permanently(
                    evaluation,
                    "fetch completed but no flake source was archived".into(),
                )
                .await;
        }

        update_evaluation_status(&self.db, eval, EvaluationStatus::Queued).await?;
        self.db.wake.eval_assign.notify_one();
        info!(evaluation_id = %evaluation, "The fetch completed. The evaluation went back into the queue so a worker can evaluate the saved source.");
        Ok(())
    }

    async fn end_continuation(
        &self,
        exec_job: ExecJobId,
        outcome: ContinuationOutcome,
    ) -> Result<()> {
        info!(%exec_job, ?outcome, "continuation eval job ended");
        self.graph
            .transition(Transition::ContinuationEnded { exec_job, outcome })
            .await
            .map(|_| ())
    }
}

fn drop_needs_new_attempt(job_id: &str) -> bool {
    match parse_eval_job_key(job_id) {
        Some((_, index)) => index == 0,
        None => exec_job_of_continuation_key(job_id).is_some(),
    }
}

fn continuation_outcome(failure: &Failure) -> ContinuationOutcome {
    match failure.kind {
        BuildFailureKind::Canceled => ContinuationOutcome::WorkerLost,
        BuildFailureKind::Transient | BuildFailureKind::InputsUnavailable => {
            ContinuationOutcome::Retry {
                error: failure.error.clone(),
            }
        }
        _ => ContinuationOutcome::Failed {
            error: failure.error.clone(),
        },
    }
}

fn remove_unstorable_build_products(job_id: &str, outputs: &mut [BuildOutput]) {
    let is_storable = |text: &str| !text.contains(char::is_control);
    let mut removed = 0;
    let mut free = MAX_BUILD_PRODUCTS_PER_REPORT;
    let mut over_limit = 0;
    for output in outputs {
        let reported = output.products.len();
        output.products.retain(|product| {
            [
                &product.file_type,
                &product.subtype,
                &product.name,
                &product.path,
            ]
            .into_iter()
            .all(|text| is_storable(text))
        });
        let storable = output.products.len();
        removed += reported - storable;
        output.products.truncate(free);
        free -= output.products.len();
        over_limit += storable - output.products.len();
    }
    if over_limit > 0 {
        warn!(%job_id, over_limit, limit = MAX_BUILD_PRODUCTS_PER_REPORT, "Build products in the build report exceed the limit. The server discarded the rest.");
    }
    if removed > 0 {
        warn!(%job_id, removed, "Discarded build products with control characters in their text. The database cannot store them.");
    }
}

#[cfg(test)]
mod build_product_tests {
    use super::*;
    use gradient_wire::types::BuildProduct;

    #[test]
    fn a_product_with_a_nul_byte_is_removed() {
        let product = |name: &str| BuildProduct {
            file_type: "file".into(),
            subtype: "doc".into(),
            name: name.into(),
            path: "/nix/store/a/file".into(),
            size: None,
        };
        let mut outputs = vec![BuildOutput {
            products: vec![product("manual.pdf"), product("bad\0name")],
            name: "out".into(),
            store_path: "/nix/store/a".into(),
            hash: String::new(),
            nar_size: None,
            nar_hash: None,
        }];

        remove_unstorable_build_products("build:a", &mut outputs);

        assert_eq!(outputs[0].products, vec![product("manual.pdf")]);
    }

    #[test]
    fn products_over_the_limit_of_one_report_are_removed() {
        let output = |name: &str, products: usize| BuildOutput {
            products: (0..products)
                .map(|i| BuildProduct {
                    file_type: "file".into(),
                    subtype: "doc".into(),
                    name: format!("{name}-{i}"),
                    path: "/nix/store/a/file".into(),
                    size: None,
                })
                .collect(),
            name: name.into(),
            store_path: "/nix/store/a".into(),
            hash: String::new(),
            nar_size: None,
            nar_hash: None,
        };
        let mut outputs = vec![
            output("out", MAX_BUILD_PRODUCTS_PER_REPORT - 1),
            output("doc", 5),
            output("man", 5),
        ];

        remove_unstorable_build_products("build:a", &mut outputs);

        let kept: Vec<usize> = outputs.iter().map(|o| o.products.len()).collect();
        assert_eq!(kept, [MAX_BUILD_PRODUCTS_PER_REPORT - 1, 1, 0]);
    }
}
