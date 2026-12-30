/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap, HashSet};

use async_trait::async_trait;
use gradient_types::*;
use gradient_util::store_path::{nix_store_path, strip_store_prefix};
use gradient_wire::constants::read_patterns_to_record;
use gradient_wire::types::{ComputeStep, DerivationOutput, StepResult};
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr, FromQueryResult, TransactionTrait};
use tracing::warn;

use super::build_output_hash_pipeline::{
    BuildOutputHashPipeline, insert_reported_hashes, missing_hash_algorithms_for_cached_paths,
};
use super::package_read_paths::find_unread_shipped_derivations;
use super::read_output_files_pipeline::{
    ReadOutputFilesPipeline, insert_output_file_report, read_completed_patterns_by_path,
};
use super::sbom_store_paths::{
    SbomStorePath, StorePathRole, project_for_evaluation, sbom_store_paths,
};
use crate::scheduling::assignment_record::SbomJobKeyParts;
use crate::store_path_content_variant_reader_choice::highest_ranked_trusted_content_variant_by_store_path_hash_for_project;

pub fn all_compute_pipelines<'a, C: ConnectionTrait + 'a>() -> [&'a dyn ComputePipeline<C>; 2] {
    [&BuildOutputHashPipeline, &ReadOutputFilesPipeline]
}

const DEFAULT_OUTPUT_NAME: &str = "out";

crate::sql! {
    CACHE_OUTPUT_PUBLIC_KEY_QUERY =
        "SELECT own.name, upstream.public_key \
         FROM unnest($1::uuid[], $2::text[]) WITH ORDINALITY path(derivation, hash, position) \
         LEFT JOIN LATERAL ( \
           SELECT o.name FROM derivation_output o \
           WHERE o.derivation = path.derivation AND o.hash = path.hash \
           ORDER BY o.name LIMIT 1) own ON true \
         LEFT JOIN LATERAL ( \
           SELECT cu.public_key FROM derivation_output o \
           JOIN cache_upstream cu ON cu.id = o.verified_by_upstream \
           WHERE o.hash = path.hash AND cu.public_key IS NOT NULL \
           ORDER BY o.derivation = path.derivation DESC, cu.id LIMIT 1) upstream ON true \
         ORDER BY path.position",
        params = [DerivationIds(64), CachedPathHashes(64)],
        tier = Sweep;

    INSERT_SBOM_UNCACHED_PATH_SQL =
        "INSERT INTO sbom_uncached_paths (evaluation, hash) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        params = [EvaluationId, CachedPathHash];

    SBOM_UNCACHED_PATH_HASHES_QUERY =
        "SELECT hash FROM sbom_uncached_paths WHERE evaluation = $1",
        params = [EvaluationId];
}

/// Find the missing data such as hashes for each store path in an SBOM evaluation. List the steps that collect that data. Return one entry per store path, in the same order. Implementations belong to `all_compute_pipelines`.
#[async_trait]
pub trait ComputePipeline<C: ConnectionTrait>: Sync {
    async fn missing_steps(
        &self,
        db: &C,
        project: ProjectId,
        paths: &[SbomStorePath],
    ) -> Result<Vec<Vec<ComputeStep>>, DbErr>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct DerivationToCompute {
    pub evaluation: EvaluationId,
    pub project: ProjectId,
    pub derivation: DerivationId,
    pub output: DerivationOutput,
    pub store_hash: String,
    pub cached_path: Option<CachedPathId>,
    pub cache_public_key: Option<String>,
    pub steps: Vec<ComputeStep>,
}

#[derive(FromQueryResult)]
struct OutputPublicKeyQuery {
    name: Option<String>,
    public_key: Option<String>,
}

async fn missing_result_jobs<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    evaluation: EvaluationId,
    mut paths: Vec<SbomStorePath>,
) -> Result<Vec<(SbomStorePath, Vec<ComputeStep>)>, DbErr> {
    let uncached = read_uncached_path_hashes(db, evaluation).await?;
    paths.retain(|path| {
        path.role != StorePathRole::StaticallyLinkedPackage && !uncached.contains(&path.hash)
    });
    let mut steps = vec![Vec::new(); paths.len()];
    for pipeline in all_compute_pipelines() {
        let missing = pipeline.missing_steps(db, project, &paths).await?;
        for (steps, missing) in steps.iter_mut().zip(missing) {
            steps.extend(missing);
        }
    }
    Ok(paths
        .into_iter()
        .zip(steps)
        .filter(|(_, steps)| !steps.is_empty())
        .collect())
}

async fn read_uncached_path_hashes<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<HashSet<String>, DbErr> {
    db.query_all_raw(SBOM_UNCACHED_PATH_HASHES_QUERY.bind([evaluation.into_inner().into()]))
        .await?
        .iter()
        .map(|row| row.try_get("", "hash"))
        .collect()
}

async fn find_output_cache_public_keys<C: ConnectionTrait>(
    db: &C,
    jobs: &[(SbomStorePath, Vec<ComputeStep>)],
) -> Result<Vec<OutputPublicKeyQuery>, DbErr> {
    let (derivations, hashes): (Vec<uuid::Uuid>, Vec<String>) = jobs
        .iter()
        .map(|(path, _)| (path.derivation.into_inner(), path.hash.clone()))
        .unzip();
    db.query_all_raw(CACHE_OUTPUT_PUBLIC_KEY_QUERY.bind([derivations.into(), hashes.into()]))
        .await?
        .iter()
        .map(|row| OutputPublicKeyQuery::from_query_result(row, ""))
        .collect()
}

pub async fn collect_pending_derivations<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<Vec<DerivationToCompute>, DbErr> {
    let Some(project) = project_for_evaluation(db, evaluation).await? else {
        return Ok(Vec::new());
    };
    let paths = sbom_store_paths(db, evaluation).await?;
    let jobs = missing_result_jobs(db, project, evaluation, paths).await?;
    if jobs.is_empty() {
        return Ok(Vec::new());
    }
    let outputs = find_output_cache_public_keys(db, &jobs).await?;
    Ok(jobs
        .into_iter()
        .zip(outputs)
        .map(|((path, steps), output)| DerivationToCompute {
            evaluation,
            project,
            derivation: path.derivation,
            output: DerivationOutput {
                name: output
                    .name
                    .unwrap_or_else(|| DEFAULT_OUTPUT_NAME.to_owned()),
                path: nix_store_path(&format!("{}-{}", path.hash, path.package)),
            },
            store_hash: path.hash,
            cached_path: path.cached_path,
            cache_public_key: output.public_key,
            steps,
        })
        .collect())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorePathReadCounts {
    pub done: usize,
    pub total: usize,
}

pub async fn load_read_counts<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<StorePathReadCounts, DbErr> {
    let Some(project) = project_for_evaluation(db, evaluation).await? else {
        return Ok(StorePathReadCounts::default());
    };
    let paths = sbom_store_paths(db, evaluation).await?;
    let total = paths
        .iter()
        .filter(|path| path.role != StorePathRole::StaticallyLinkedPackage)
        .count();
    let missing = missing_result_jobs(db, project, evaluation, paths)
        .await?
        .len();
    Ok(StorePathReadCounts {
        done: total - missing,
        total,
    })
}

pub async fn any_missing_result<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<bool, DbErr> {
    let Some(project) = project_for_evaluation(db, evaluation).await? else {
        return Ok(false);
    };
    let paths = sbom_store_paths(db, evaluation).await?;
    if !find_unread_shipped_derivations(db, project, evaluation, &paths)
        .await?
        .is_empty()
    {
        return Ok(true);
    }
    Ok(!missing_result_jobs(db, project, evaluation, paths)
        .await?
        .is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestedResultsPresence {
    AllStored,
    SomeMissing,
    NoTrustedCopy,
}

pub async fn all_step_results_stored<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    store_hash: &str,
    steps: &[ComputeStep],
) -> Result<RequestedResultsPresence, DbErr> {
    let stored = highest_ranked_trusted_content_variant_by_store_path_hash_for_project(
        db,
        project,
        &[store_hash.to_owned()],
    )
    .await?;
    let Some(copy) = stored.get(store_hash).map(|copy| copy.id) else {
        return Ok(RequestedResultsPresence::NoTrustedCopy);
    };
    let missing = missing_hash_algorithms_for_cached_paths(db, &[copy])
        .await?
        .remove(&copy)
        .unwrap_or_default();
    let read: HashMap<CachedPathId, BTreeSet<String>> =
        read_completed_patterns_by_path(db, &[copy]).await?;
    let is_read = |pattern: &String| {
        read.get(&copy)
            .is_some_and(|patterns| patterns.contains(pattern))
    };
    let all_stored = steps.iter().all(|step| match step {
        ComputeStep::HashNarOutputs(algorithms) => {
            algorithms.iter().all(|done| !missing.nar.contains(done))
        }
        ComputeStep::HashOutputFiles(algorithms) => {
            algorithms.iter().all(|done| !missing.files.contains(done))
        }
        ComputeStep::ReadOutputFiles(patterns) => {
            read_patterns_to_record(patterns).iter().all(is_read)
        }
        ComputeStep::Prefetch | ComputeStep::Build | ComputeStep::Upload => true,
    });
    Ok(if all_stored {
        RequestedResultsPresence::AllStored
    } else {
        RequestedResultsPresence::SomeMissing
    })
}

pub async fn record_uncached_path<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
    store_hash: &str,
) -> Result<(), DbErr> {
    db.execute_raw(
        INSERT_SBOM_UNCACHED_PATH_SQL.bind([evaluation.into_inner().into(), store_hash.into()]),
    )
    .await
    .map(|_| ())
}

fn drop_reports_for_other_store_path<R>(
    job: &SbomJobKeyParts,
    reports: &mut Vec<R>,
    store_path: fn(&R) -> &str,
) {
    let reported = reports.len();
    reports.retain(|report| {
        strip_store_prefix(store_path(report))
            .split_once('-')
            .is_some_and(|(hash, _)| hash == job.store_hash)
    });
    let dropped = reported - reports.len();
    if dropped > 0 {
        warn!(evaluation = %job.evaluation, derivation = %job.derivation, store_hash = %job.store_hash, dropped, "A worker reported results for store paths that do not belong to its job. The server did not store these results.");
    }
}

pub async fn store_compute_result<C>(
    db: &C,
    job: &SbomJobKeyParts,
    result: StepResult,
) -> Result<(), DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    match result {
        StepResult::OutputHashes(mut reports) => {
            drop_reports_for_other_store_path(job, &mut reports, |report| &report.store_path);
            insert_reported_hashes(db, job.evaluation, job.derivation, &reports)
                .await
                .map(|_| ())
        }
        StepResult::OutputFiles(mut reports) => {
            drop_reports_for_other_store_path(job, &mut reports, |report| &report.store_path);
            insert_output_file_report(db, job.evaluation, job.derivation, &reports).await
        }
    }
}
