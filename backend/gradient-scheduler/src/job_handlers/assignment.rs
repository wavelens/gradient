/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::events::worker;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use tokio::task::JoinHandle;
use tracing::{Instrument as _, info, warn};

use gradient_db::DbContext;
use gradient_db::graph::can_start::WaitingBuildWithInputs;
use gradient_db::scheduling::build_claim::query_builds_without_compile_cache;
use gradient_db::scheduling::build_input_closure::{
    ClosureQueryRow, copy_input_store_paths_to_builds, read_derivation_closure_rows_for_builds,
};
use gradient_graph::{
    BatchClaimResult, BuildClaim, BuildClaimResult, Graph, OrphanCause, Transition,
};
use gradient_types::*;
use gradient_util::telemetry::{MinuteStats, metric};
use gradient_wire::types::{BuildFailureKind, CompileCache, Job};

use crate::actor::{
    ABORTED_BUILD_REASON, BUILD_ALREADY_TAKEN_REASON, DATABASE_ERROR_REASON, SchedulerMsg,
    UnclaimedReason,
};
use crate::cluster::Failure;
use crate::jobs::{Assignment, AssignmentRecord, DispatchAction, PendingJob};
use crate::missing_download_paths::stored_store_path_to_bloom_filter_probe_words;
use crate::{ReportedTimeline, Scheduler};

fn unfinished_path_hashes<'a>(
    paths: impl IntoIterator<Item = &'a String>,
) -> impl Iterator<Item = &'a str> {
    paths.into_iter().filter_map(|path| {
        let (hash, _) = path.rsplit('/').next()?.split_once('-')?;
        Some(hash)
    })
}

#[derive(Default)]
struct MissingInputRows {
    drv_rows: Vec<ClosureQueryRow>,
    path_rows: Vec<ClosureQueryRow>,
}

impl Scheduler {
    pub async fn claim_assignments_for_worker(
        &self,
        worker_id: &str,
        picked: Vec<Assignment>,
    ) -> Vec<Assignment> {
        let connection = self.worker_connection_ids.lock().get(worker_id).copied();
        let (uncommitted, picked): (Vec<_>, Vec<_>) =
            picked.into_iter().enumerate().partition(|(_, a)| {
                matches!(
                    a.assignment_kind,
                    DispatchAction::UncommittedInputAssignment { .. }
                )
            });
        let (builds, others): (Vec<_>, Vec<_>) = picked
            .into_iter()
            .partition(|(_, a)| a.assignment_record.derivation_build.is_some());
        let mut kept = self
            .claim_other_assignments(worker_id, connection, others)
            .await;
        let (mut assignments_to_send, mut missing_inputs) = self
            .claim_picked_build_assignments(worker_id, connection, builds)
            .await;
        let (uncommitted, missing_committed_inputs) = self
            .read_missing_committed_inputs(worker_id, uncommitted)
            .await;
        assignments_to_send.extend(uncommitted);
        missing_inputs
            .drv_rows
            .extend(missing_committed_inputs.drv_rows);
        missing_inputs
            .path_rows
            .extend(missing_committed_inputs.path_rows);
        self.assign_missing_input_closure(worker_id, &mut assignments_to_send, missing_inputs)
            .await;
        self.remove_compile_cache_before_worker(&mut assignments_to_send)
            .await;
        kept.extend(assignments_to_send);
        kept.sort_unstable_by_key(|(position, _)| *position);
        kept.into_iter().map(|(_, a)| a).collect()
    }

    pub async fn keep_still_assigned(
        &self,
        worker_id: &str,
        claimed: Vec<Assignment>,
    ) -> Vec<Assignment> {
        let assignments: Vec<(String, DispatchedJobId)> = claimed
            .iter()
            .filter(|a| matches!(a.assignment_kind, DispatchAction::ClaimAndAssign))
            .map(|a| (a.job_id().to_owned(), a.assignment_id()))
            .collect();
        if assignments.is_empty() {
            return claimed;
        }
        let asked_core = self.published_core_id();
        let mut answer = self.can_send_assignments(worker_id, &assignments).await;
        if let Err(error) = &answer {
            warn!(%worker_id, %error, "The scheduler did not answer whether the worker still held the claimed jobs. The server sent the same question again.");
            self.wait_for_other_core(asked_core).await;
            answer = self.can_send_assignments(worker_id, &assignments).await;
        }
        let can_send = match answer {
            Ok(can_send) => can_send,
            Err(error) => {
                warn!(%worker_id, %error, "The scheduler gave no answer on whether the worker still held the claimed jobs. The server sent the jobs without this check.");
                return claimed;
            }
        };
        let refused: HashMap<String, DispatchedJobId> = assignments
            .into_iter()
            .zip(can_send)
            .filter_map(|(assignment, can_send)| (!can_send).then_some(assignment))
            .collect();
        for (job_id, assignment_id) in &refused {
            info!(%worker_id, %job_id, "A user aborted the job, or the worker lost access to the project, before the server sent it.");
            self.close_unsent_assignment(worker_id, job_id, *assignment_id)
                .await;
        }
        claimed
            .into_iter()
            .filter(|a| refused.get(a.job_id()) != Some(&a.assignment_id()))
            .collect()
    }

    async fn can_send_assignments(
        &self,
        worker_id: &str,
        assignments: &[(String, DispatchedJobId)],
    ) -> anyhow::Result<Vec<bool>> {
        let (worker, assignments) = (worker_id.to_owned(), assignments.to_vec());
        self.call(|reply| SchedulerMsg::CanSendAssignments {
            worker,
            assignments,
            reply,
        })
        .await
    }

    async fn claim_other_assignments(
        &self,
        worker_id: &str,
        connection: Option<WorkerConnectionId>,
        others: Vec<(usize, Assignment)>,
    ) -> Vec<(usize, Assignment)> {
        let mut claimed = Vec::with_capacity(others.len());
        for (position, a) in others {
            match claim(
                &self.db,
                &self.graph,
                worker_id,
                connection,
                &a.assignment_record,
                self.minute_stats,
            )
            .instrument(tracing::debug_span!("claim_dispatch"))
            .await
            {
                Ok(true) => {
                    self.announce_assignment(worker_id, &a.assignment_record);
                    claimed.push((position, a));
                }
                Ok(false) => {
                    self.return_unclaimed_assignment(worker_id, &a, UnclaimedReason::ClaimLost)
                        .await;
                }
                Err(e) => {
                    warn!(error = format!("{e:#}"), %worker_id, job_id = %a.job_id(), "dispatch record not written; assignment withdrawn");
                    self.return_unclaimed_assignment(worker_id, &a, UnclaimedReason::ClaimFailed)
                        .await;
                }
            }
        }
        claimed
    }

    async fn claim_picked_build_assignments(
        &self,
        worker_id: &str,
        connection: Option<WorkerConnectionId>,
        builds: Vec<(usize, Assignment)>,
    ) -> (Vec<(usize, Assignment)>, MissingInputRows) {
        if builds.is_empty() {
            return (Vec::new(), MissingInputRows::default());
        }
        let (positions, builds): (Vec<usize>, Vec<Assignment>) = builds.into_iter().unzip();
        let started_at = std::time::Instant::now();
        let claimed = match connection {
            Some(connection) => {
                self.claim_picked_builds(worker_id, connection, builds)
                    .instrument(tracing::debug_span!("claim_build_batch"))
                    .await
            }
            None => {
                warn!(%worker_id, "The worker has no open connection on this server instance, so the scheduler did not write the dispatch row.");
                Err(builds)
            }
        };
        record_dispatch_step_ms("claim write", started_at);
        match claimed {
            Ok(results) => {
                let mut started = Vec::new();
                let mut started_projects = HashMap::new();
                for (a, result) in &results {
                    if let Some(derivation) = derivation_needing_input_closure(a, *result) {
                        started.push(derivation);
                        started_projects.insert(derivation, a.project_id);
                    }
                }
                let results = positions.into_iter().zip(results);
                let read_at = std::time::Instant::now();
                let missing_inputs = self
                    .read_missing_inputs(worker_id, &started, &started_projects)
                    .await;
                record_dispatch_step_ms("claim closure read", read_at);
                match missing_inputs {
                    Some(missing_inputs) => (
                        self.keep_claimed_assignments(worker_id, results).await,
                        missing_inputs,
                    ),
                    None => {
                        let (without_closure, sendable): (Vec<_>, Vec<_>) =
                            results.partition(|(_, (a, result))| {
                                derivation_needing_input_closure(a, *result).is_some()
                            });
                        self.requeue_builds_without_closure(
                            worker_id,
                            without_closure.into_iter().map(|(_, (a, _))| a),
                        )
                        .await;
                        (
                            self.keep_claimed_assignments(worker_id, sendable.into_iter())
                                .await,
                            MissingInputRows::default(),
                        )
                    }
                }
            }
            Err(picked) => {
                for a in picked {
                    if matches!(
                        a.assignment_kind,
                        DispatchAction::EarlyAssignmentInputsCommitted { .. }
                    ) {
                        self.keep_or_abort_early_assignment(worker_id, a, None)
                            .await;
                    } else {
                        self.return_unclaimed_assignment(
                            worker_id,
                            &a,
                            UnclaimedReason::ClaimFailed,
                        )
                        .await;
                    }
                }
                (Vec::new(), MissingInputRows::default())
            }
        }
    }

    async fn read_missing_committed_inputs(
        &self,
        worker_id: &str,
        assignments: Vec<(usize, Assignment)>,
    ) -> (Vec<(usize, Assignment)>, MissingInputRows) {
        let project_ids_by_derivation: HashMap<DerivationId, ProjectId> = assignments
            .iter()
            .filter_map(|(_, a)| a.pending.derivation_build_job())
            .map(|(_, build)| (build.derivation, build.project_id))
            .collect();
        let builds: Vec<DerivationId> = project_ids_by_derivation.keys().copied().collect();
        let Some(mut missing_inputs) = self
            .read_missing_inputs(worker_id, &builds, &project_ids_by_derivation)
            .await
        else {
            for (_, a) in &assignments {
                self.abort_waiting_assignment(a.job_id(), DATABASE_ERROR_REASON)
                    .await;
            }
            return (Vec::new(), MissingInputRows::default());
        };
        let uploading_outputs: HashSet<(DerivationId, &str)> = assignments
            .iter()
            .filter_map(|(_, a)| match &a.assignment_kind {
                DispatchAction::UncommittedInputAssignment {
                    uncommitted_input_paths,
                    uncommitted_indirect_input_paths,
                } => Some((
                    a.pending.derivation_build_job()?.1.derivation,
                    uncommitted_input_paths
                        .iter()
                        .chain(uncommitted_indirect_input_paths),
                )),
                _ => None,
            })
            .flat_map(|(build, paths)| unfinished_path_hashes(paths).map(move |hash| (build, hash)))
            .collect();
        missing_inputs
            .path_rows
            .retain(|row| !uploading_outputs.contains(&(row.build, row.hash.as_str())));
        (assignments, missing_inputs)
    }

    pub(crate) async fn read_missing_worker_build_inputs(
        &self,
        worker_id: &str,
        builds: &[&WaitingBuildWithInputs],
        jobs: &HashMap<DerivationBuildId, PendingJob>,
    ) -> Option<HashMap<DerivationId, Vec<ClosureQueryRow>>> {
        let project_ids_by_derivation: HashMap<DerivationId, ProjectId> = builds
            .iter()
            .filter_map(|build| {
                let job = jobs.get(&build.derivation_build)?;
                Some((build.derivation, job.project_id()))
            })
            .collect();
        let derivations: Vec<DerivationId> = project_ids_by_derivation.keys().copied().collect();
        let MissingInputRows {
            drv_rows,
            mut path_rows,
        } = self
            .read_missing_inputs(worker_id, &derivations, &project_ids_by_derivation)
            .await?;
        let unfinished: HashMap<DerivationId, HashSet<&str>> = builds
            .iter()
            .map(|build| {
                let hashes = unfinished_path_hashes(&build.pending_input_paths);
                (build.derivation, hashes.collect())
            })
            .collect();
        path_rows.retain(|row| {
            !unfinished
                .get(&row.build)
                .is_some_and(|hashes| hashes.contains(row.hash.as_str()))
        });
        let path_rows = self
            .missing_input_closure_rows(worker_id, path_rows, &project_ids_by_derivation)
            .await;
        let mut rows: HashMap<DerivationId, Vec<ClosureQueryRow>> = HashMap::new();
        for row in drv_rows.into_iter().chain(path_rows) {
            rows.entry(row.build).or_default().push(row);
        }
        Some(rows)
    }

    async fn read_missing_inputs(
        &self,
        worker_id: &str,
        builds: &[DerivationId],
        project_ids_by_derivation: &HashMap<DerivationId, ProjectId>,
    ) -> Option<MissingInputRows> {
        if builds.is_empty() {
            return Some(MissingInputRows::default());
        }
        let budget = transition_budget(self.db.config.proto.worker_heartbeat_timeout_secs);
        let deadline = tokio::time::Instant::now() + budget;
        let drv_read = read_derivation_closure_rows_for_builds(
            &self.db.worker_db,
            &self.db.memory.derivation_dependencies,
            builds,
        );
        let drv_rows = match tokio::time::timeout_at(deadline, drv_read).await {
            Ok(Ok(rows)) => rows,
            Ok(Err(e)) => {
                warn!(error = %e, builds = builds.len(), "The scheduler couldn't read the input closure of the started builds from the database. The builds go back to the queue. No build can reach a worker without its .drv files.");
                return None;
            }
            Err(_) => {
                warn!(
                    builds = builds.len(),
                    budget_ms = budget.as_millis(),
                    "The read of input closures for a started build exceeded its time budget. The build is back in the queue, so no build can reach a worker without a `.drv` file."
                );
                return None;
            }
        };

        let mappers = self
            .load_store_path_mappers(project_ids_by_derivation)
            .await;
        let drv_rows_with_words: Vec<(ClosureQueryRow, Option<[u64; 2]>)> = drv_rows
            .into_iter()
            .map(|row| {
                let words = closure_query_bloom_words(&row, project_ids_by_derivation, &mappers);
                (row, words)
            })
            .collect();
        let mut seen = HashSet::new();
        let derivations: Vec<(DerivationId, Option<[u64; 2]>)> = drv_rows_with_words
            .iter()
            .filter_map(|(row, words)| {
                let derivation = row.derivation?;
                seen.insert((derivation, *words))
                    .then_some((derivation, *words))
            })
            .collect();
        let Some(lacking) = self.missing_derivations(worker_id, derivations).await else {
            return Some(MissingInputRows::default());
        };
        let drv_rows: Vec<ClosureQueryRow> = drv_rows_with_words
            .into_iter()
            .filter_map(|(row, words)| {
                let derivation = row.derivation?;
                lacking.contains(&derivation).then_some(ClosureQueryRow {
                    bloom_probe_words: words,
                    ..row
                })
            })
            .collect();

        let path_read =
            copy_input_store_paths_to_builds(&self.db.worker_db, builds, &drv_rows, &lacking);
        let path_rows = match tokio::time::timeout_at(deadline, path_read).await {
            Ok(Ok(rows)) => rows,
            Ok(Err(e)) => {
                warn!(error = %e, builds = builds.len(), "The scheduler couldn't read the input closure of the started builds from the database. The builds go back to the queue. No build can reach a worker without its .drv files.");
                return None;
            }
            Err(_) => {
                warn!(
                    builds = builds.len(),
                    budget_ms = budget.as_millis(),
                    "The read of input closures for a started build exceeded its time budget. The build is back in the queue, so no build can reach a worker without a `.drv` file."
                );
                return None;
            }
        };

        Some(MissingInputRows {
            drv_rows,
            path_rows,
        })
    }

    async fn missing_derivations(
        &self,
        worker_id: &str,
        derivations: Vec<(DerivationId, Option<[u64; 2]>)>,
    ) -> Option<HashSet<DerivationId>> {
        if derivations.is_empty() {
            return Some(HashSet::new());
        }
        let worker = worker_id.to_owned();
        match self
            .call(|reply| SchedulerMsg::MissingDrvFiles {
                worker,
                derivations,
                reply,
            })
            .await
        {
            Ok(lacking) => Some(lacking.into_iter().collect()),
            Err(e) => {
                warn!(%worker_id, error = %e, "The scheduler failed to check which .drv files the worker already had. The scheduler sent the build without the input closure and the worker fetched the inputs itself.");
                None
            }
        }
    }

    async fn load_store_path_mappers(
        &self,
        project_ids_by_derivation: &HashMap<DerivationId, ProjectId>,
    ) -> HashMap<ProjectId, Option<StorePathMapper>> {
        let mut mappers = HashMap::new();
        for project in project_ids_by_derivation.values() {
            if !mappers.contains_key(project) {
                mappers.insert(*project, self.db.project_mapper(*project).await.ok());
            }
        }
        mappers
    }

    async fn requeue_builds_without_closure(
        &self,
        worker_id: &str,
        assignments: impl Iterator<Item = Assignment>,
    ) {
        let assignments: Vec<Assignment> = assignments.collect();
        if assignments.is_empty() {
            return;
        }
        self.record_abandoned_dispatch_claims("error", assignments.len());
        let job_ids = assignments.iter().map(|a| a.job_id().to_owned()).collect();
        self.requeue_unaccepted_assignments(worker_id, job_ids)
            .await;
        for a in &assignments {
            self.return_unclaimed_assignment(worker_id, a, UnclaimedReason::ClaimFailed)
                .await;
        }
    }

    async fn assign_missing_input_closure(
        &self,
        worker_id: &str,
        kept: &mut [(usize, Assignment)],
        missing_inputs: MissingInputRows,
    ) {
        let project_ids_by_derivation: HashMap<DerivationId, ProjectId> = kept
            .iter()
            .filter_map(|(_, a)| a.pending.derivation_build_job())
            .map(|(_, build)| (build.derivation, build.project_id))
            .collect();
        let mut missing: Vec<ClosureQueryRow> = missing_inputs
            .drv_rows
            .into_iter()
            .filter(|row| project_ids_by_derivation.contains_key(&row.build))
            .collect();
        let path_rows = missing_inputs
            .path_rows
            .into_iter()
            .filter(|row| project_ids_by_derivation.contains_key(&row.build))
            .collect();
        missing.extend(
            self.missing_input_closure_rows(worker_id, path_rows, &project_ids_by_derivation)
                .await,
        );
        assign_won_build_inputs(kept, missing);
    }

    async fn remove_compile_cache_before_worker(&self, kept: &mut [(usize, Assignment)]) {
        let cached: Vec<(DerivationBuildId, [&mut Option<CompileCache>; 2])> = kept
            .iter_mut()
            .filter_map(|(_, assignment)| {
                let shared_build = assignment.assignment_record.derivation_build?;
                let (Job::Compute(sent), PendingJob::Compute(pending)) =
                    (&mut assignment.job, &mut assignment.pending)
                else {
                    return None;
                };
                let sent = &mut sent.build.compile_cache;
                sent.is_some()
                    .then_some((shared_build, [sent, &mut pending.job.build.compile_cache]))
            })
            .collect();
        if cached.is_empty() {
            return;
        }
        let shared_builds: Vec<DerivationBuildId> = cached
            .iter()
            .map(|(shared_build, _)| *shared_build)
            .collect();
        let builds_without_compile_cache =
            query_builds_without_compile_cache(&self.db.worker_db, &shared_builds)
                .await
                .unwrap_or_else(|error| {
                    warn!(%error, "The scheduler failed to check whether the builds can use the compile cache. Workers get the builds without the compile cache.");
                    shared_builds.into_iter().collect()
                });
        for (shared_build, compile_caches) in cached {
            if builds_without_compile_cache.contains(&shared_build) {
                for compile_cache in compile_caches {
                    *compile_cache = None;
                }
            }
        }
    }

    pub async fn missing_input_closure_rows(
        &self,
        worker_id: &str,
        rows: Vec<ClosureQueryRow>,
        project_ids_by_derivation: &HashMap<DerivationId, ProjectId>,
    ) -> Vec<ClosureQueryRow> {
        if rows.is_empty() {
            return rows;
        }
        let mappers = self
            .load_store_path_mappers(project_ids_by_derivation)
            .await;
        let rows: Vec<(ClosureQueryRow, Option<[u64; 2]>)> = rows
            .into_iter()
            .map(|row| {
                let words = closure_query_bloom_words(&row, project_ids_by_derivation, &mappers);
                (row, words)
            })
            .collect();
        let probe_words: HashSet<[u64; 2]> = rows.iter().filter_map(|(_, words)| *words).collect();
        let worker = worker_id.to_owned();
        let missing = match self
            .call(|reply| SchedulerMsg::MissingInputClosureRows {
                worker,
                probe_words: probe_words.into_iter().collect(),
                reply,
            })
            .await
        {
            Ok(missing) => missing,
            Err(e) => {
                warn!(%worker_id, error = %e, "The scheduler failed to check which paths in the input closure the worker already had. The scheduler sent the build without the input closure and the worker fetched the inputs itself.");
                return Vec::new();
            }
        };
        rows.into_iter()
            .filter(|(_, words)| words.is_none_or(|words| missing.contains(&words)))
            .map(|(row, words)| ClosureQueryRow {
                bloom_probe_words: words,
                ..row
            })
            .collect()
    }

    async fn keep_claimed_assignments(
        &self,
        worker_id: &str,
        results: impl Iterator<Item = (usize, (Assignment, BuildClaimResult))>,
    ) -> Vec<(usize, Assignment)> {
        let mut kept = Vec::new();
        for (position, (a, result)) in results {
            if matches!(
                a.assignment_kind,
                DispatchAction::EarlyAssignmentInputsCommitted { .. }
            ) {
                kept.extend(
                    self.keep_or_abort_early_assignment(worker_id, a, Some(result))
                        .await
                        .map(|a| (position, a)),
                );
                continue;
            }
            match result {
                BuildClaimResult::Claimed => {
                    self.announce_assignment(worker_id, &a.assignment_record);
                    kept.push((position, a));
                }
                BuildClaimResult::ClaimRejected => {
                    self.return_unclaimed_assignment(worker_id, &a, UnclaimedReason::ClaimLost)
                        .await;
                }
                BuildClaimResult::BuildAborted => {
                    self.drop_assignment(worker_id, a.job_id()).await;
                }
            }
        }
        kept
    }

    async fn keep_or_abort_early_assignment(
        &self,
        worker_id: &str,
        a: Assignment,
        result: Option<BuildClaimResult>,
    ) -> Option<Assignment> {
        match result {
            Some(BuildClaimResult::Claimed) => {
                if self.clear_early_assignment(worker_id, a.job_id()).await {
                    self.announce_assignment(worker_id, &a.assignment_record);
                    return Some(a);
                }
                self.requeue_unaccepted_assignments(worker_id, vec![a.job_id().to_owned()])
                    .await;
            }
            Some(BuildClaimResult::BuildAborted) => {
                self.abort_waiting_assignment(a.job_id(), ABORTED_BUILD_REASON)
                    .await;
            }
            Some(BuildClaimResult::ClaimRejected) => {
                self.withdraw_waiting_assignment(&a, BUILD_ALREADY_TAKEN_REASON)
                    .await;
            }
            None => {
                self.withdraw_waiting_assignment(&a, DATABASE_ERROR_REASON)
                    .await;
            }
        }
        None
    }

    async fn withdraw_waiting_assignment(&self, a: &Assignment, reason: &'static str) {
        self.abort_waiting_assignment(a.job_id(), reason).await;
        if let Some((_, build)) = a.pending.derivation_build_job() {
            self.db.memory.startable_set.enter([build.derivation]);
        }
    }

    pub(crate) async fn claim_picked_builds(
        &self,
        worker_id: &str,
        connection: WorkerConnectionId,
        picked: Vec<Assignment>,
    ) -> Result<Vec<(Assignment, BuildClaimResult)>, Vec<Assignment>> {
        let now = now();
        let claims = picked
            .iter()
            .map(|a| claim_from_assignment(a, worker_id, connection, now))
            .collect();
        let graph = Arc::clone(&self.graph);
        let worker = worker_id.to_owned();
        let mut claim = self
            .db
            .shutdown
            .spawn(async move { graph.claim_build_batch(&worker, connection, claims).await });
        let budget = transition_budget(self.db.config.proto.worker_heartbeat_timeout_secs);
        let error = match tokio::time::timeout(budget, &mut claim).await {
            Ok(Ok(Ok(BatchClaimResult { results }))) => {
                let aborted = results
                    .iter()
                    .filter(|r| **r == BuildClaimResult::BuildAborted)
                    .count();
                self.record_abandoned_dispatch_claims("aborted", aborted);
                return Ok(picked.into_iter().zip(results).collect());
            }
            Ok(Ok(Err(e))) => e,
            Ok(Err(e)) => e.into(),
            Err(_) => {
                warn!(%worker_id, builds = picked.len(), budget_ms = budget.as_millis(), "The claim for a batch build exceeded its time budget. The builds return to pending. Builds that the claim can still commit return to the queue.");
                self.record_abandoned_dispatch_claims("error", picked.len());
                // A claim can run past its time budget and still commit. Workers don't take those
                // builds. They go back to the queue at the end of the claim.
                let job_ids = picked.iter().map(|a| a.job_id().to_owned()).collect();
                let scheduler = self.clone();
                let worker = worker_id.to_owned();
                self.db.shutdown.spawn(async move {
                    scheduler
                        .requeue_late_claimed_builds(&worker, claim, job_ids)
                        .await
                });
                return Err(picked);
            }
        };
        warn!(error = format!("{error:#}"), %worker_id, builds = picked.len(), "The batch build claim failed. The builds go back to pending.");
        self.record_abandoned_dispatch_claims("error", picked.len());
        Err(picked)
    }

    async fn requeue_late_claimed_builds(
        &self,
        worker_id: &str,
        claim: JoinHandle<anyhow::Result<BatchClaimResult>>,
        job_ids: Vec<String>,
    ) {
        let Ok(Ok(BatchClaimResult { results, .. })) = claim.await else {
            return;
        };
        let claimed = job_ids
            .into_iter()
            .zip(results)
            .filter(|(_, result)| *result == BuildClaimResult::Claimed)
            .map(|(job_id, _)| job_id)
            .collect();
        self.requeue_unaccepted_assignments(worker_id, claimed)
            .await;
    }

    async fn close_unsent_assignment(
        &self,
        worker_id: &str,
        job_id: &str,
        assignment_id: DispatchedJobId,
    ) {
        if matches!(
            self.owns_dispatch(worker_id, job_id, assignment_id).await,
            Ok(true)
        ) {
            let failure = Failure {
                error: ABORTED_BUILD_REASON.to_owned(),
                kind: BuildFailureKind::Aborted,
                missing_paths: Vec::new(),
            };
            let report = ReportedTimeline::received(Vec::new(), 0);
            if let Err(e) = self
                .handle_job_failed(worker_id, job_id, assignment_id, failure, None, report)
                .await
            {
                warn!(error = %e, %worker_id, %job_id, "Failed to end a job that was aborted before the server sent it to the worker.");
            }
            return;
        }

        crate::build::close_dispatch_rows_and_requeue_jobs(
            &self.db,
            &self.graph,
            &[assignment_id],
            &HashMap::new(),
            OrphanCause::AssignmentNotAccepted,
        )
        .await;
        self.build_kick.kick();
    }

    pub async fn requeue_unaccepted_assignments(&self, worker_id: &str, job_ids: Vec<String>) {
        let closed = match gradient_db::scheduling::assignment_record::close_worker_open_dispatches(
            &self.db.worker_db,
            worker_id,
            &job_ids,
        )
        .await
        {
            Ok(closed) => closed,
            Err(e) => {
                warn!(error = %e, %worker_id, ?job_ids, "Dispatch rows for assignments that the worker did not accept remained open.");
                return;
            }
        };
        crate::build::requeue_closed_keys(
            &self.db,
            &self.graph,
            &closed,
            &HashMap::new(),
            OrphanCause::AssignmentNotAccepted,
        )
        .await;
    }

    fn record_abandoned_dispatch_claims(&self, label: &str, claims: usize) {
        for _ in 0..claims {
            self.minute_stats
                .record(metric::ABANDONED_DISPATCH_CLAIMS, label, 1.0);
        }
    }

    async fn return_unclaimed_assignment(
        &self,
        worker_id: &str,
        a: &Assignment,
        reason: UnclaimedReason,
    ) {
        let (worker, job_id) = (worker_id.to_owned(), a.job_id().to_owned());
        let exec_attempt = self
            .call(|reply| SchedulerMsg::ReturnUnclaimedAssignment {
                worker,
                job_id,
                reason,
                reply,
            })
            .await
            .ok()
            .flatten();
        if reason == UnclaimedReason::ClaimLost {
            self.unregister_worker_if_connection_closed(worker_id).await;
        }
        match (reason, &a.pending, exec_attempt) {
            (UnclaimedReason::ClaimLost, PendingJob::Compute(job), _)
                if job.derivation_build.is_some() =>
            {
                self.db.memory.startable_set.enter([job.derivation]);
            }
            (UnclaimedReason::ClaimLost, PendingJob::Eval(_), _) => {
                self.abort_evaluation_if_failed(a.pending.evaluation_id())
                    .await;
            }
            (UnclaimedReason::ClaimFailed, _, Some(attempt)) => {
                self.end_rejected_exec_attempt_as_lost(worker_id, a.job_id(), attempt)
                    .await;
            }
            _ => {}
        }
    }

    pub async fn release_worker_slot(
        &self,
        worker_id: &str,
        job_id: &str,
        assignment_id: DispatchedJobId,
        job_succeeded: bool,
    ) {
        let _ = self
            .cast(SchedulerMsg::JobFinished {
                worker: worker_id.to_owned(),
                job_id: job_id.to_owned(),
                assignment_id,
                job_succeeded,
            })
            .await;
    }

    pub async fn apply_job_not_ended(&self, worker_id: &str, job_id: &str) {
        let _ = self
            .cast(SchedulerMsg::ResetJobForReportResend {
                worker: worker_id.to_owned(),
                job_id: job_id.to_owned(),
                disconnect_job_hold_duration: self.disconnect_job_hold_duration(None),
            })
            .await;
    }

    pub(crate) async fn drop_assignment(&self, worker_id: &str, job_id: &str) {
        let worker = worker_id.to_owned();
        let job_id = job_id.to_owned();
        let _ = self
            .call(|reply| SchedulerMsg::Release {
                worker,
                job_id,
                reply,
            })
            .await;
    }

    pub async fn withdraw_assignment(&self, worker_id: &str, job_id: &str) {
        self.requeue_unaccepted_assignments(worker_id, vec![job_id.to_owned()])
            .await;
        self.job_rejected(worker_id, job_id, true).await;
    }

    pub async fn job_rejected(&self, worker_id: &str, job_id: &str, job_limit_exceeded: bool) {
        if gradient_db::scheduling::assignment_record::exec_job_of_key(job_id).is_some() {
            return self.exec_rejected(worker_id, job_id).await;
        }
        let worker = worker_id.to_owned();
        let job_id = job_id.to_owned();
        let _ = self
            .call(|reply| SchedulerMsg::Rejected {
                worker,
                job_id,
                job_limit_exceeded,
                reply,
            })
            .await;
    }

    pub async fn project_for_job(&self, job_id: &str) -> Option<ProjectId> {
        self.active_or_held_job(job_id)
            .await
            .map(|j| j.project_id())
    }

    pub(crate) fn announce_assignment(&self, worker_id: &str, record: &AssignmentRecord) {
        self.db.events.publish(worker::JobDispatched {
            job_key: record.job_id.clone(),
            project: record.project,
            worker_id: worker_id.to_owned(),
            kind: i16::from(record.kind),
            score: record.score,
            build_id: record.derivation_build,
            evaluation_id: record.evaluation_id,
        });
    }
}

const TRANSITION_CEILING_MS: u64 = 60_000;

const TRANSITION_FLOOR_MS: u64 = 500;

fn record_dispatch_step_ms(step: &str, started: std::time::Instant) {
    gradient_util::telemetry::STATS.record(
        metric::DISPATCH_MS,
        step,
        started.elapsed().as_secs_f64() * 1000.0,
    );
}

fn transition_budget(heartbeat_timeout_secs: u64) -> Duration {
    let ms = match heartbeat_timeout_secs {
        0 => TRANSITION_CEILING_MS,
        timeout => {
            (timeout.saturating_mul(1000) / 2).clamp(TRANSITION_FLOOR_MS, TRANSITION_CEILING_MS)
        }
    };

    Duration::from_millis(ms)
}

fn window_count(job_context: &serde_json::Value, key: &str) -> Option<i32> {
    job_context[key]
        .as_i64()
        .and_then(|n| i32::try_from(n).ok())
}

pub(crate) fn assignment_row(
    rec: &AssignmentRecord,
    worker_id: &str,
    connection: WorkerConnectionId,
    now: chrono::NaiveDateTime,
) -> gradient_entity::dispatched_job::Model {
    let is_sbom_outputs_job = rec.kind
        == gradient_entity::dispatched_job::DispatchedJobKind::Compute
        && rec.derivation_build.is_none();
    let input_metrics = (!is_sbom_outputs_job).then_some(&rec.job_context);
    gradient_entity::dispatched_job::Model {
        id: rec.assignment_id,
        kind: rec.kind,
        evaluation_id: rec.evaluation_id,
        project: rec.project,
        task: rec.task,
        worker_id: worker_id.to_owned(),
        worker_connection: Some(connection),
        job_id: Some(rec.job_id.clone()),
        score: rec.score,
        queued_at: rec.queued_at,
        ready_at: Some(rec.ready_at),
        dispatched_at: now,
        score_breakdown: rec.score_breakdown.clone(),
        worker_context: rec.worker_context.clone(),
        job_context: rec.job_context.clone(),
        instance_context: Some(rec.instance_context.clone()),
        candidates: rec.prior_refusals.clone(),
        created_at: now,
        missing_nar_size: input_metrics.and_then(|context| context["missing_nar_size"].as_i64()),
        missing_count: input_metrics.and_then(|context| window_count(context, "missing_count")),
        dependency_count: input_metrics
            .and_then(|context| window_count(context, "dependency_count")),
        ..Default::default()
    }
}

fn derivation_needing_input_closure(
    a: &Assignment,
    result: BuildClaimResult,
) -> Option<DerivationId> {
    let (_, build) = a.pending.derivation_build_job()?;
    let early = matches!(
        a.assignment_kind,
        DispatchAction::EarlyAssignmentInputsCommitted { .. }
    );
    (result == BuildClaimResult::Claimed && !a.assignment_record.substitute && !early)
        .then_some(build.derivation)
}

fn closure_query_bloom_words(
    row: &ClosureQueryRow,
    project_ids_by_derivation: &HashMap<DerivationId, ProjectId>,
    mappers: &HashMap<ProjectId, Option<StorePathMapper>>,
) -> Option<[u64; 2]> {
    let hash_rewriting_mapper = project_ids_by_derivation
        .get(&row.build)
        .and_then(|project| mappers.get(project)?.as_ref())
        .filter(|mapper| !mapper.preserves_hashes());
    match hash_rewriting_mapper {
        Some(mapper) => stored_store_path_to_bloom_filter_probe_words(
            Some(mapper),
            &format!("{}-{}", row.hash, row.name),
        ),
        None => row.bloom_probe_words,
    }
}

fn assign_won_build_inputs(kept: &mut [(usize, Assignment)], rows: Vec<ClosureQueryRow>) {
    let mut rows_of_build: HashMap<DerivationId, Vec<ClosureQueryRow>> = HashMap::new();
    for row in rows {
        rows_of_build.entry(row.build).or_default().push(row);
    }
    for (_, assignment) in kept {
        if let Some((_, build)) = assignment.pending.derivation_build_job() {
            assignment.input_closure_rows =
                rows_of_build.remove(&build.derivation).unwrap_or_default();
        }
    }
}

pub(crate) fn claim_from_assignment(
    a: &Assignment,
    worker_id: &str,
    connection: WorkerConnectionId,
    now: chrono::NaiveDateTime,
) -> BuildClaim {
    let rec = &a.assignment_record;
    BuildClaim {
        dispatch_row: assignment_row(rec, worker_id, connection, now),
        derivation_build: rec
            .derivation_build
            .expect("only build assignments are claimed in a batch"),
        output_names_to_substitute: rec.substitute.then(|| rec.output_names.clone()),
        build_context: a.pending.build_context_or_null(),
    }
}

pub(crate) async fn assigned_transition(
    config: &RuntimeConfig,
    graph: &Graph,
    worker_id: &str,
    rec: &AssignmentRecord,
) -> anyhow::Result<bool> {
    let Some(exec) = &rec.exec else {
        return Ok(true);
    };
    let transition = Transition::ExecJobAssigned {
        exec_job: exec.exec_job,
        attempt: exec.attempt,
        number: exec.number,
        assignment: rec.assignment_id,
        worker: worker_id.to_owned(),
        retries_cap: exec.retries_cap,
        token_hash: exec.token_hash.clone(),
        token_expires_at: exec.token_expires_at,
        master_port: exec.master_port,
    };
    let budget = transition_budget(config.proto.worker_heartbeat_timeout_secs);
    match tokio::time::timeout(budget, graph.transition(transition)).await {
        Ok(moved) => moved
            .map(|report| !report.already_aborted)
            .context("Dispatched transition"),
        Err(_) => Err(anyhow::anyhow!(
            "Dispatched transition exceeded {}s",
            budget.as_secs()
        )),
    }
}

/// The `dispatched_job` row is the only evidence that a job was dispatched. This row must exist
/// before the session can receive the assignment. No earlier first report from the worker can
/// occur. Close the row just written after a transition failure.
async fn claim(
    db: &DbContext,
    graph: &Graph,
    worker_id: &str,
    connection: Option<WorkerConnectionId>,
    rec: &AssignmentRecord,
    stats: &MinuteStats,
) -> anyhow::Result<bool> {
    let Some(connection) = connection else {
        anyhow::bail!(
            "The worker has no open connection on this server instance, so the scheduler did not write the dispatch row."
        );
    };
    let won = gradient_db::scheduling::assignment_record::claim_assignment(
        &db.worker_db,
        assignment_row(rec, worker_id, connection, now()),
        rec.into(),
    )
    .await
    .context("dispatched_job claim")?;
    if !won || rec.exec.is_none() {
        return Ok(won);
    }

    let moved = assigned_transition(&db.config, graph, worker_id, rec).await;
    if !matches!(moved, Ok(true)) {
        stats.record(
            metric::ABANDONED_DISPATCH_CLAIMS,
            if moved.is_err() { "error" } else { "aborted" },
            1.0,
        );
        if let Err(e) = gradient_db::scheduling::assignment_record::abandon_open_assignment(
            &db.worker_db,
            rec.assignment_id,
        )
        .await
        {
            warn!(error = %e, dispatch = %rec.assignment_id, "dispatch row left open after a failed transition");
        }
    }

    moved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::PendingJob;
    use crate::test_jobs::{build_job, sbom_outputs_job};
    use gradient_wire::types::Job;

    fn build_assignment(derivation: DerivationId) -> (usize, Assignment) {
        let mut pending = build_job(
            EvaluationId::now_v7(),
            ProjectId::now_v7(),
            DerivationBuildId::now_v7(),
        );
        pending.derivation = derivation;
        (0, compute_assignment(pending))
    }

    fn compute_assignment(pending: crate::jobs::PendingComputeJob) -> Assignment {
        let now = now();
        Assignment {
            job: Job::Compute(pending.job.clone()),
            ram_need: Default::default(),
            outputs_present: false,
            project_id: pending.project_id,
            assignment_record: AssignmentRecord {
                job_id: "build:x".into(),
                assignment_id: DispatchedJobId::now_v7(),
                kind: gradient_entity::dispatched_job::DispatchedJobKind::Compute,
                derivation_build: pending.derivation_build,
                evaluation_id: pending.evaluation_id,
                project: pending.project_id,
                task: None,
                score: 0.0,
                queued_at: now,
                ready_at: now,
                score_breakdown: serde_json::Value::Null,
                worker_context: serde_json::Value::Null,
                job_context: serde_json::Value::Null,
                instance_context: serde_json::Value::Null,
                prior_refusals: None,
                substitute: false,
                output_names: vec![],
                choice: None,
                slot_busy_seconds: None,
                exec: None,
            },
            pending: PendingJob::Compute(pending),
            input_closure_rows: Vec::new(),
            assignment_kind: crate::jobs::DispatchAction::ClaimAndAssign,
        }
    }

    #[test]
    fn only_a_shared_build_records_input_metrics() {
        let (evaluation, project) = (EvaluationId::now_v7(), ProjectId::now_v7());
        let missing_count = |pending| {
            let mut record = compute_assignment(pending).assignment_record;
            record.job_context = serde_json::json!({ "missing_count": 4 });
            assignment_row(&record, "w1", WorkerConnectionId::now_v7(), now()).missing_count
        };

        assert_eq!(
            missing_count(build_job(evaluation, project, DerivationBuildId::now_v7())),
            Some(4)
        );
        assert_eq!(missing_count(sbom_outputs_job(evaluation, project)), None);
    }

    #[test]
    fn a_claimed_sbom_outputs_job_needs_no_input_closure() {
        let hash = compute_assignment(sbom_outputs_job(
            EvaluationId::now_v7(),
            ProjectId::now_v7(),
        ));

        assert_eq!(
            derivation_needing_input_closure(&hash, BuildClaimResult::Claimed),
            None
        );
    }

    fn row(build: DerivationId, hash: &str) -> ClosureQueryRow {
        ClosureQueryRow {
            build,
            hash: hash.into(),
            name: "n".into(),
            derivation: None,
            bloom_probe_words: None,
        }
    }

    #[test]
    fn closure_rows_reach_only_the_assignment_of_their_build() {
        let (first, second, other) = (
            DerivationId::now_v7(),
            DerivationId::now_v7(),
            DerivationId::now_v7(),
        );
        let mut kept = [build_assignment(first), build_assignment(second)];
        let rows = vec![row(first, "a"), row(other, "z"), row(first, "b")];

        assign_won_build_inputs(&mut kept, rows);

        let hashes = |at: usize| -> Vec<&str> {
            kept[at]
                .1
                .input_closure_rows
                .iter()
                .map(|r| r.hash.as_str())
                .collect()
        };
        assert_eq!(hashes(0), ["a", "b"]);
        assert!(hashes(1).is_empty());
    }

    #[test]
    fn only_a_started_build_that_is_no_substitute_and_not_committed_early_needs_its_closure() {
        let derivation = DerivationId::now_v7();
        let (_, built) = build_assignment(derivation);
        let (_, mut substitute) = build_assignment(derivation);
        substitute.assignment_record.substitute = true;
        let (_, mut committed_early) = build_assignment(derivation);
        committed_early.assignment_kind = DispatchAction::EarlyAssignmentInputsCommitted {
            committed_input_paths: Vec::new(),
        };

        assert_eq!(
            derivation_needing_input_closure(&built, BuildClaimResult::Claimed),
            Some(derivation)
        );
        for result in [
            BuildClaimResult::ClaimRejected,
            BuildClaimResult::BuildAborted,
        ] {
            assert_eq!(derivation_needing_input_closure(&built, result), None);
        }
        assert_eq!(
            derivation_needing_input_closure(&substitute, BuildClaimResult::Claimed),
            None
        );
        assert_eq!(
            derivation_needing_input_closure(&committed_early, BuildClaimResult::Claimed),
            None
        );
    }

    #[test]
    fn the_budget_expires_before_the_liveness_deadline() {
        for timeout in [1_u64, 2, 10, 30, 60, 120, 600, 3600] {
            assert!(
                transition_budget(timeout) < Duration::from_secs(timeout),
                "budget for a {timeout}s deadline: {:?}",
                transition_budget(timeout)
            );
        }
    }

    #[test]
    fn the_budget_is_bounded_at_both_ends() {
        assert_eq!(
            transition_budget(0),
            Duration::from_millis(TRANSITION_CEILING_MS)
        );
        assert_eq!(
            transition_budget(u64::MAX),
            Duration::from_millis(TRANSITION_CEILING_MS)
        );
        assert_eq!(
            transition_budget(1),
            Duration::from_millis(TRANSITION_FLOOR_MS)
        );
    }
}
