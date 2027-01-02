/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Builds are saved in the same transaction as the builds they depend on. A refused build rolls
//! back all writes of its transaction. No build is visible or signed before its inputs are saved
//! with the content that the build used.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context as _, anyhow};
use gradient_db::graph::can_start::{lock_seed_shared_builds, queue_created_builds};
use gradient_db::scheduling::build_claim::{WorkerClaims, claim_builds_for_workers};
use gradient_db::status::emit_transition_effects;
use gradient_db::store_path_content_variant_reader_choice::{
    SharedBuildProjectInputHashes, read_allowed_input_copies,
};
use gradient_db::{DbContext, is_retryable_connection_failure};
use gradient_types::{DerivationBuildId, DerivationId};
use gradient_util::nix_hash::normalize_nar_hash;
use gradient_util::supervision::SupervisorHealth;
use tracing::warn;

use crate::messages::{
    BuildClaimResult, BuildCompleted, BuildSaveResult, CommittedBuild, FinishedBuildSave,
    NarCommit, QueuedBuildOutput,
};
use crate::record_writer::PendingWork;
use crate::writer::{
    FAILED_BATCH_REPORT_BUDGET, FAILED_BATCH_SINGLE_REPORT_BUDGET, GraphWriterTransactionLimits,
    NAR_COMMIT_BUDGET, claim_landed_paths, close_completed_dispatched_jobs,
    commit_with_object_check, query_builds_still_building, record_graph_health, record_signatures,
    remove_unreferenced_uploads, store_path_hash,
};
use crate::{build_output, nar, transition};

pub(crate) const MAX_BUILDS_PER_TRANSACTION: usize = 32;
pub(crate) const TRANSACTION_KIND: &str = "finished_builds";

#[derive(Debug, thiserror::Error)]
#[error("Some builds of this transaction can't be saved. The transaction runs again without them.")]
struct RefusedBuilds(Vec<(DerivationId, BuildSaveResult)>);

pub(crate) async fn save_build_batch(
    ctx: &DbContext,
    health: Option<&SupervisorHealth>,
    pending_records: &PendingWork,
    builds: &[FinishedBuildSave],
) -> Vec<BuildSaveResult> {
    let mut results: HashMap<DerivationId, BuildSaveResult> = HashMap::new();
    let mut max_builds = MAX_BUILDS_PER_TRANSACTION;
    let mut limits = GraphWriterTransactionLimits::for_message_kind(TRANSACTION_KIND);
    let started = Instant::now();
    loop {
        let batch = select_next_builds(builds, pending_records, &mut results, max_builds);
        if batch.is_empty() {
            break;
        }
        if max_builds == 1 && started.elapsed() >= FAILED_BATCH_REPORT_BUDGET {
            let late = "The time limit for saving the builds one by one is over.";
            results.extend(
                batch
                    .iter()
                    .map(|build| (build.derivation, BuildSaveResult::Failed(late.to_owned()))),
            );
            continue;
        }

        let saved = save_in_one_transaction(ctx, limits, &batch).await;
        record_graph_health(
            health,
            &saved.as_ref().map(|_| ()).map_err(|e| anyhow!("{e}")),
        );
        match saved {
            Ok(saved) => results.extend(
                batch
                    .iter()
                    .zip(saved)
                    .map(|(build, saved)| (build.derivation, BuildSaveResult::Saved(saved))),
            ),
            Err(e) => match e.downcast::<RefusedBuilds>() {
                Ok(refused) => results.extend(refused.0),
                Err(e) if batch.len() == 1 || is_retryable_connection_failure(&e) => {
                    results.extend(batch.iter().map(|build| {
                        (build.derivation, BuildSaveResult::Failed(format!("{e:#}")))
                    }));
                }
                Err(e) => {
                    warn!(
                        builds = batch.len(),
                        error = format!("{e:#}"),
                        "Saving the finished builds in one transaction failed. Each build now gets its own transaction."
                    );
                    max_builds = 1;
                    limits.transaction_wall_clock_time_limit = FAILED_BATCH_SINGLE_REPORT_BUDGET;
                }
            },
        }
    }

    builds
        .iter()
        .map(|build| {
            results
                .remove(&build.derivation)
                .unwrap_or(BuildSaveResult::InputNotSaved)
        })
        .collect()
}

fn select_next_builds<'a>(
    builds: &'a [FinishedBuildSave],
    pending_records: &PendingWork,
    results: &mut HashMap<DerivationId, BuildSaveResult>,
    max_builds: usize,
) -> Vec<&'a FinishedBuildSave> {
    let mut batch: Vec<&FinishedBuildSave> = Vec::new();
    let mut paths: HashSet<&str> = HashSet::new();
    for build in builds {
        if results.contains_key(&build.derivation) {
            continue;
        }
        let input_not_saved = build.pending_inputs.iter().any(|input| {
            results
                .get(input)
                .is_some_and(|result| !matches!(result, BuildSaveResult::Saved(_)))
        });
        if input_not_saved {
            results.insert(build.derivation, BuildSaveResult::InputNotSaved);
            continue;
        }
        let records_pending = build
            .nars
            .iter()
            .filter_map(|nar| store_path_hash(&nar.store_path))
            .any(|hash| pending_records.has_hash(&hash));
        if records_pending {
            results.insert(build.derivation, BuildSaveResult::EvaluationRecordsPending);
            continue;
        }

        let over_limit = batch.len() == max_builds
            || (!batch.is_empty() && paths.len() + build.nars.len() > NAR_COMMIT_BUDGET);
        let repeats_path = build
            .nars
            .iter()
            .any(|nar| paths.contains(nar.store_path.as_str()));
        if over_limit || repeats_path {
            break;
        }
        paths.extend(build.nars.iter().map(|nar| nar.store_path.as_str()));
        batch.push(build);
    }
    batch
}

async fn save_in_one_transaction(
    ctx: &DbContext,
    limits: GraphWriterTransactionLimits,
    builds: &[&FinishedBuildSave],
) -> anyhow::Result<Vec<CommittedBuild>> {
    let reports: &Vec<QueuedBuildOutput> =
        &builds.iter().map(|build| build.output.clone()).collect();
    let commits: &Vec<NarCommit> = &builds
        .iter()
        .flat_map(|build| build.nars.iter().cloned())
        .collect();
    let saved = commit_with_object_check(ctx, limits, commits, |scoped, existing| async move {
        write_finished_build_batch(&scoped, builds, reports, commits, &existing).await
    })
    .await?;

    let committed: Vec<_> = saved.iter().flat_map(|build| &build.nars).collect();
    remove_unreferenced_uploads(ctx, commits.iter().zip(committed.iter().copied())).await;
    for (commit, done) in commits.iter().zip(committed) {
        nar::after_commit(ctx, done, &commit.store_path);
    }
    Ok(saved)
}

async fn write_finished_build_batch(
    scoped: &DbContext,
    builds: &[&FinishedBuildSave],
    reports: &[QueuedBuildOutput],
    commits: &[NarCommit],
    existing: &Arc<nar::UploadKeyExistence>,
) -> anyhow::Result<Vec<CommittedBuild>> {
    let txn = scoped.worker_db.as_transaction().context(
        "The finished builds must be written inside a transaction. The locks on the shared builds end with it.",
    )?;
    let derivations: Vec<DerivationId> = builds.iter().map(|build| build.derivation).collect();
    let _locked_until_commit = lock_seed_shared_builds(txn, &derivations).await?;
    let queued = queue_created_builds(txn, &derivations).await?;
    emit_transition_effects(scoped, &queued).await?;
    let shared_builds: Vec<DerivationBuildId> = builds
        .iter()
        .map(|build| build.claim.derivation_build)
        .collect();
    transition::ready(scoped, &shared_builds, &[]).await?;
    claim_builds(scoped, builds).await?;

    let (_, filled_path_hashes) = build_output::write_build_outputs(scoped, reports).await?;
    if !filled_path_hashes.is_empty() {
        record_signatures(scoped, &filled_path_hashes).await?;
    }
    let mut committed: Vec<anyhow::Result<_>> = nar::commit_batch(scoped, commits, existing)
        .await?
        .into_iter()
        .map(Ok)
        .collect();
    let mut substitute_logs = claim_landed_paths(scoped, commits, &mut committed)
        .await?
        .into_iter();

    let refused = find_builds_with_mismatched_inputs(scoped, builds).await?;
    if !refused.is_empty() {
        return Err(RefusedBuilds(refused).into());
    }

    let completed: Vec<BuildCompleted> = builds
        .iter()
        .map(|build| BuildCompleted {
            shared_build: build.claim.derivation_build,
            dispatched_job: build.claim.dispatch_row.id,
            received_at: build.received_at,
        })
        .collect();
    close_completed_dispatched_jobs(scoped, &completed).await?;
    let still_building: HashSet<DerivationBuildId> = query_builds_still_building(
        scoped,
        completed.iter().map(|build| build.shared_build).collect(),
    )
    .await?
    .into_iter()
    .collect();
    let incomplete: Vec<_> = builds
        .iter()
        .filter(|build| still_building.contains(&build.claim.derivation_build))
        .map(|build| {
            let error = "The build is still not complete after all its outputs were saved.";
            (build.derivation, BuildSaveResult::Failed(error.to_owned()))
        })
        .collect();
    if !incomplete.is_empty() {
        return Err(RefusedBuilds(incomplete).into());
    }

    let mut committed = committed.into_iter();
    builds
        .iter()
        .map(|build| {
            let nars = committed
                .by_ref()
                .take(build.nars.len())
                .zip(substitute_logs.by_ref())
                .map(|(done, logs)| {
                    let mut done = done?;
                    done.substitute_logs = logs;
                    Ok(done)
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            Ok(CommittedBuild { nars })
        })
        .collect()
}

async fn claim_builds(scoped: &DbContext, builds: &[&FinishedBuildSave]) -> anyhow::Result<()> {
    let claims: Vec<WorkerClaims<'_>> = builds
        .iter()
        .map(|build| WorkerClaims {
            worker_id: &build.worker_id,
            connection: build.connection,
            claims: std::slice::from_ref(&build.claim),
        })
        .collect();
    let refused: Vec<_> = claim_builds_for_workers(scoped, &claims)
        .await?
        .into_iter()
        .flat_map(|claimed| claimed.results)
        .zip(builds)
        .filter_map(|(result, build)| {
            let refused = match result {
                BuildClaimResult::Claimed => return None,
                BuildClaimResult::ClaimRejected => BuildSaveResult::ClaimRejected,
                BuildClaimResult::BuildAborted => BuildSaveResult::BuildAborted,
            };
            Some((build.derivation, refused))
        })
        .collect();
    if refused.is_empty() {
        Ok(())
    } else {
        Err(RefusedBuilds(refused).into())
    }
}

async fn find_builds_with_mismatched_inputs(
    scoped: &DbContext,
    builds: &[&FinishedBuildSave],
) -> anyhow::Result<Vec<(DerivationId, BuildSaveResult)>> {
    let requests: Vec<SharedBuildProjectInputHashes> = builds
        .iter()
        .map(|build| SharedBuildProjectInputHashes {
            derivation_build: build.claim.derivation_build,
            project: build.claim.dispatch_row.project,
            hashes: build
                .inputs
                .iter()
                .filter_map(|input| store_path_hash(&input.store_path))
                .collect(),
        })
        .collect();
    let copies = read_allowed_input_copies(
        &scoped.worker_db,
        scoped.config.trust.isolate_projects,
        &requests,
    )
    .await?;
    Ok(builds
        .iter()
        .filter(|build| {
            !build.inputs.iter().all(|input| {
                store_path_hash(&input.store_path)
                    .and_then(|hash| copies.get(&(build.claim.derivation_build, hash)))
                    .is_some_and(|copy| {
                        normalize_nar_hash(&copy.nar_hash) == normalize_nar_hash(&input.nar_hash)
                    })
            })
        })
        .map(|build| (build.derivation, BuildSaveResult::InputsDiffer))
        .collect())
}
