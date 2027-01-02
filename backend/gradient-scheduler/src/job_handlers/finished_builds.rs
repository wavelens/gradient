/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Context as _;
use gradient_db::store_path_content_variant_trust::{
    ProvenWorkerCredentialIds, find_worker_credentials_for_project_job,
};
use gradient_entity::dispatched_job::DispatchedJobOutcome;
use gradient_graph::{
    BuildSaveResult, CommittedBuild, FinishedBuildSave, NarCommit, NarCommitContent,
    QueuedBuildOutput, StoredContentProducer,
};
use gradient_types::ids::{DerivationId, DispatchedJobId, ProjectId, WorkerConnectionId};
use gradient_types::now;
use tracing::warn;

use super::assignment::claim_from_assignment;
use super::build_status::remove_unstorable_build_products;
use crate::actor::SchedulerMsg;
use crate::early_build_result::{
    EarlyBuildResult, FinishedEarlyBuild, UnrecordedOutput, WorkerEarlyBuilds,
};
use crate::loops::compute_closure_sizes;
use crate::uncommitted_job_assignments::WorkerUncommittedBuilds;
use crate::{ReportedTimeline, Scheduler};

const WORKER_DISCONNECTED: &str = "The worker disconnected before the server saved the build.";

impl Scheduler {
    pub async fn outputs_saved_before_inputs(
        &self,
        worker_id: &str,
        job_id: &str,
        assignment_id: DispatchedJobId,
        result: Arc<EarlyBuildResult>,
    ) {
        let (worker, job_id) = (worker_id.to_owned(), job_id.to_owned());
        let _ = self
            .cast(SchedulerMsg::OutputsSavedBeforeInputs {
                worker,
                job_id,
                assignment_id,
                result,
            })
            .await;
    }

    pub fn handle_saved_build_completed(
        &self,
        assignment_id: DispatchedJobId,
        report: ReportedTimeline,
    ) {
        self.enqueue_job_timeline(assignment_id, DispatchedJobOutcome::Completed, report);
    }

    pub(crate) fn save_finished_builds(&self, batch: WorkerEarlyBuilds) {
        let scheduler = self.clone();
        self.db.shutdown.spawn(async move {
            let mut next = Some(batch);
            while let Some(batch) = next {
                next = scheduler.save_worker_early_builds(batch).await;
            }
        });
    }

    async fn save_worker_early_builds(
        &self,
        batch: WorkerEarlyBuilds,
    ) -> Option<WorkerEarlyBuilds> {
        let WorkerEarlyBuilds {
            worker,
            builds,
            worker_builds,
        } = batch;
        self.assign_builds_behind_batch(&worker, &builds, &worker_builds);
        let saved = match self.finished_build_saves(&worker, &builds).await {
            Ok(saves) => self.graph.commit_builds(saves).await,
            Err(error) => Err(error),
        };
        let results = saved.unwrap_or_else(|error| {
            warn!(worker_id = %worker, builds = builds.len(), error = format!("{error:#}"), "The server failed to save the finished builds. The builds go back into the queue.");
            vec![BuildSaveResult::Failed(format!("{error:#}")); builds.len()]
        });

        let mut builds_to_queue = Vec::new();
        let mut without_closure_size = Vec::new();
        for (build, result) in builds.iter().zip(&results) {
            match result {
                BuildSaveResult::Saved(committed) => {
                    self.after_build_save(&worker, build, committed);
                    without_closure_size.extend(
                        build
                            .assignment
                            .pending
                            .derivation_build_job()
                            .filter(|(_, pending)| !pending.closure_size_already_stored)
                            .map(|(_, pending)| pending.derivation),
                    );
                }
                BuildSaveResult::ClaimRejected
                | BuildSaveResult::InputsDiffer
                | BuildSaveResult::InputNotSaved => {
                    builds_to_queue.push(build.derivation);
                }
                BuildSaveResult::Failed(error) => {
                    warn!(worker_id = %worker, job_id = build.assignment.job_id(), %error, "The server failed to save the finished builds. The builds go back into the queue.");
                    builds_to_queue.push(build.derivation);
                }
                BuildSaveResult::BuildAborted | BuildSaveResult::EvaluationRecordsPending => {}
            }
        }
        let next = self
            .call(|reply| SchedulerMsg::BatchSaveDone {
                worker,
                results: builds.into_iter().zip(results).collect(),
                reply,
            })
            .await
            .unwrap_or_else(|error| {
                warn!(%error, "The server saved the finished builds, but the scheduler did not take the result.");
                None
            });
        if !builds_to_queue.is_empty() {
            self.db.memory.startable_set.enter(builds_to_queue);
        }
        self.store_closure_sizes(without_closure_size);
        if next.is_none() && self.has_import_waits().await {
            self.build_kick.kick();
        }
        next
    }

    fn store_closure_sizes(&self, derivations: Vec<DerivationId>) {
        if derivations.is_empty() {
            return;
        }
        let scheduler = self.clone();
        self.db.shutdown.spawn(async move {
            let sizes = compute_closure_sizes(
                &scheduler.db.worker_db,
                &scheduler.db.memory.derivation_dependencies,
                &derivations,
            )
            .await;
            scheduler
                .graph
                .queue_ready_stamp(Vec::new(), sizes.into_iter().collect());
        });
    }

    fn assign_builds_behind_batch(
        &self,
        worker: &str,
        builds: &[FinishedEarlyBuild],
        worker_builds: &WorkerUncommittedBuilds,
    ) {
        let inputs: HashSet<DerivationId> = builds
            .iter()
            .flat_map(|build| build.pending_inputs.iter().copied())
            .collect();
        for build in builds
            .iter()
            .filter(|build| !inputs.contains(&build.derivation))
        {
            let Some((report, _)) = build.result.report_with_stored_outputs() else {
                continue;
            };
            let output_paths = report
                .outputs
                .into_iter()
                .map(|output| output.store_path)
                .collect();
            self.assign_next_builds(
                worker,
                build.derivation,
                output_paths,
                worker_builds.clone(),
            );
        }
    }

    async fn finished_build_saves(
        &self,
        worker: &str,
        builds: &[FinishedEarlyBuild],
    ) -> anyhow::Result<Vec<FinishedBuildSave>> {
        let connection = self
            .current_worker_connection_id(worker)
            .context(WORKER_DISCONNECTED)?;
        let mut credentials_by_project: HashMap<ProjectId, ProvenWorkerCredentialIds> =
            HashMap::new();
        let mut saves = Vec::with_capacity(builds.len());
        for build in builds {
            let project = build.assignment.project_id;
            let credentials = match credentials_by_project.get(&project) {
                Some(credentials) => credentials.clone(),
                None => {
                    let found = find_worker_credentials_for_project_job(
                        &self.db.worker_db,
                        worker,
                        project,
                    )
                    .await?;
                    credentials_by_project.insert(project, found.clone());
                    found
                }
            };
            saves.push(
                self.finished_build_save(worker, connection, build, credentials)
                    .await?,
            );
        }
        Ok(saves)
    }

    async fn finished_build_save(
        &self,
        worker: &str,
        connection: WorkerConnectionId,
        build: &FinishedEarlyBuild,
        credentials: ProvenWorkerCredentialIds,
    ) -> anyhow::Result<FinishedBuildSave> {
        let (job_id, assignment_id) = (build.assignment.job_id(), build.assignment.assignment_id());
        let (shared_build, pending) = build
            .assignment
            .pending
            .derivation_build_job()
            .with_context(|| format!("job {job_id} is not a build"))?;
        let (mut report, stored) = build
            .result
            .report_with_stored_outputs()
            .with_context(|| format!("job {job_id} has outputs that are not stored"))?;
        let metrics = self
            .request_limited_build_metrics(
                worker,
                job_id,
                report.metrics,
                pending.job.build.build_cores,
            )
            .await?;
        remove_unstorable_build_products(job_id, &mut report.outputs);
        Ok(FinishedBuildSave {
            derivation: build.derivation,
            pending_inputs: build.pending_inputs.clone(),
            worker_id: worker.to_owned(),
            connection,
            claim: claim_from_assignment(&build.assignment, worker, connection, now()),
            output: QueuedBuildOutput {
                shared_build,
                dispatched_job: assignment_id,
                outputs: report.outputs,
                metrics,
                substituted: false,
                used_compile_cache: false,
                other_derivations_on_worker: Vec::new(),
            },
            nars: stored
                .into_iter()
                .map(|output| {
                    nar_commit(
                        output,
                        StoredContentProducer::Worker {
                            project: build.assignment.project_id,
                            credentials: credentials.clone(),
                            dispatched_job: Some(assignment_id),
                        },
                    )
                })
                .collect(),
            inputs: report.inputs,
            received_at: report.received_at,
        })
    }

    fn after_build_save(
        &self,
        worker: &str,
        build: &FinishedEarlyBuild,
        committed: &CommittedBuild,
    ) {
        let store_paths = build
            .result
            .report_with_stored_outputs()
            .into_iter()
            .flat_map(|(_, stored)| stored)
            .map(|output| output.store_path);
        build.result.set_saved_with_build(
            store_paths
                .zip(committed.nars.iter().map(|nar| nar.signed.clone()))
                .collect(),
        );
        self.announce_assignment(worker, &build.assignment.assignment_record);
        crate::build_time_longest_chain::remove_finished_derivation_from_cache(
            &self.critical_path_cache,
            build.derivation,
        );
        self.fetch_substitute_logs(
            committed
                .nars
                .iter()
                .flat_map(|nar| nar.substitute_logs.iter().cloned())
                .collect(),
        );
    }
}

fn nar_commit(output: UnrecordedOutput, producer: StoredContentProducer) -> NarCommit {
    NarCommit {
        store_path: output.store_path,
        content: NarCommitContent::ServerComputedNarAndCompressedFileHashesAndSizes(
            output.verified,
        ),
        references: output.references,
        deriver: output.deriver,
        ca: output.ca,
        producer,
    }
}
